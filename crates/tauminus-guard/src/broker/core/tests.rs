// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::spool::Record;
use crate::wire::{HelperId, Num, Text};

const FLAGGED: &str = "rm -rf /srv/app";
const CLEAN: &str = "git status";

fn key(n: u8) -> Key {
    Key::new(&format!("{n:02x}").repeat(16)).unwrap()
}

fn hello() -> ToDesktop {
    ToDesktop::Hello {
        protocol: 1,
        version: "0.0.0",
        os: "linux",
        arch: "x86_64",
        spool: "/s.jsonl".to_owned(),
        helper: HelperId {
            inode: "1".to_owned(),
            mtime: "2".to_owned(),
            sha256: "0".repeat(64),
        },
    }
}

fn policy(revision: u64) -> FromDesktop {
    FromDesktop::Policy {
        revision: Num(revision),
        active: true,
        allow: Vec::new(),
        deny: vec!["forbidden-tool*".to_owned()],
    }
}

fn register(agent: &Key) -> FromDesktop {
    let name = serde_json::from_str("\"agent\"").unwrap();
    FromDesktop::Register {
        agent: agent.clone(),
        session: None,
        _name: name,
    }
}

fn check(agent: &Key, command: &str) -> Request {
    Request::Check {
        protocol: Num(PROTOCOL),
        agent: agent.clone(),
        session: None,
        cwd: Text::new("/srv".to_owned()).unwrap(),
        command: Text::new(command.to_owned()).unwrap(),
    }
}

/// A core with a fake clock, past `hello`, with policy revision 1 and
/// agent 1 registered, its outputs cleared.
struct Rig {
    core: Core,
    now: Instant,
    next_conn: ConnId,
    /// The helper watch never reports a comparison. Off by default: the
    /// watch answers each request at once.
    helper_stalled: bool,
}

impl Rig {
    fn new() -> Self {
        let now = Instant::now();
        let mut rig = Self {
            core: Core::new(now, hello()),
            now,
            next_conn: 1,
            helper_stalled: false,
        };
        rig.desktop(FromDesktop::Hello { protocol: Num(1) });
        rig.desktop(policy(1));
        rig.desktop(register(&key(1)));
        rig.core.take();
        rig
    }

    fn desktop(&mut self, frame: FromDesktop) -> Vec<Output> {
        self.core.desktop(self.now, frame);
        let outputs = self.core.take();
        if !self.helper_stalled && asks_for_a_helper_check(&outputs) > 0 {
            self.core.helper_checked(self.now);
        }
        outputs
    }

    fn advance(&mut self, by: Duration) -> Vec<Output> {
        self.now += by;
        self.core.tick(self.now);
        self.core.take()
    }

    /// Sends a request; returns its connection and the outputs.
    fn request(&mut self, request: Request) -> (ConnId, Vec<Output>) {
        let conn = self.next_conn;
        self.next_conn += 1;
        self.core.request(self.now, self.now, conn, request);
        (conn, self.core.take())
    }

    /// Runs every `Evaluate` in `outputs` and those that follow, as the
    /// worker would, and returns everything else.
    fn work(&mut self, mut outputs: Vec<Output>) -> Vec<Output> {
        let mut rest = Vec::new();
        while !outputs.is_empty() {
            for output in std::mem::take(&mut outputs) {
                match output {
                    Output::Evaluate {
                        id,
                        policy,
                        command,
                    } => {
                        let verdict = policy.check(&command);
                        self.core
                            .evaluated(self.now, id, policy.revision.get(), Ok(&verdict));
                        outputs.extend(self.core.take());
                    }
                    other => rest.push(other),
                }
            }
        }
        rest
    }

    /// A check of `command` by agent 1, evaluated.
    fn call(&mut self, command: &str) -> (ConnId, Vec<Output>) {
        let (conn, outputs) = self.request(check(&key(1), command));
        (conn, self.work(outputs))
    }

    /// A flagged call, held. Returns its connection and call id.
    fn hold(&mut self) -> (ConnId, u64) {
        let (conn, outputs) = self.call(FLAGGED);
        let id = held(&outputs).expect("held");
        assert_eq!(reply(&outputs, conn), None);
        (conn, id)
    }
}

fn reply(outputs: &[Output], conn: ConnId) -> Option<Reply> {
    outputs.iter().find_map(|output| match output {
        Output::Reply(c, reply) if *c == conn => Some(reply.clone()),
        _ => None,
    })
}

fn held(outputs: &[Output]) -> Option<u64> {
    outputs.iter().find_map(|output| match output {
        Output::Desktop(ToDesktop::Held(fields)) => Some(fields.id),
        _ => None,
    })
}

fn exit(outputs: &[Output]) -> Option<Exit> {
    outputs.iter().find_map(|output| match output {
        Output::Exit(exit) => Some(*exit),
        _ => None,
    })
}

fn records(outputs: &[Output]) -> Vec<(Outcome, &'static str)> {
    outputs
        .iter()
        .filter_map(|output| match output {
            Output::Desktop(ToDesktop::Call {
                outcome, reason, ..
            }) => Some((*outcome, *reason)),
            _ => None,
        })
        .collect()
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "compared against reply(), which is optional"
)]
fn denied(reason: Reason) -> Option<Reply> {
    Some(Reply::deny(reason))
}

#[test]
fn hello_comes_first_and_starts_the_lock() {
    let mut core = Core::new(Instant::now(), hello());
    core.desktop(Instant::now(), FromDesktop::Hello { protocol: Num(1) });
    let outputs = core.take();
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::Hello { .. })
    ));
    assert!(matches!(outputs[1], Output::StartLock));

    for first in [FromDesktop::Hello { protocol: Num(2) }, policy(1)] {
        let mut core = Core::new(Instant::now(), hello());
        core.desktop(Instant::now(), first);
        assert_eq!(exit(&core.take()), Some(Exit::Error("protocol-error")));
    }
    let mut rig = Rig::new();
    let outputs = rig.desktop(FromDesktop::Hello { protocol: Num(1) });
    assert_eq!(exit(&outputs), Some(Exit::Error("protocol-error")));
}

#[test]
fn a_clean_command_is_allowed_with_no_round_trip() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.call(CLEAN);
    assert_eq!(reply(&outputs, conn), Some(Reply::allow()));
    assert_eq!(held(&outputs), None);
    assert_eq!(records(&outputs), [(Outcome::Allowed, "")]);
}

/// The position of the first output that matches.
fn position(outputs: &[Output], what: impl Fn(&Output) -> bool) -> usize {
    outputs.iter().position(what).expect("no such output")
}

#[test]
fn every_record_goes_out_before_its_verdict() {
    let mut rig = Rig::new();
    let is_record = |o: &Output| matches!(o, Output::Desktop(ToDesktop::Call { .. }));
    let (conn, outputs) = rig.call(CLEAN);
    let is_reply = |o: &Output| matches!(o, Output::Reply(c, _) if *c == conn);
    assert!(position(&outputs, is_record) < position(&outputs, is_reply));

    let (conn, id) = rig.hold();
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Allow,
    });
    let is_reply = |o: &Output| matches!(o, Output::Reply(c, _) if *c == conn);
    assert!(position(&outputs, is_record) < position(&outputs, is_reply));

    let (conn, outputs) = rig.request(check(&key(9), CLEAN));
    let is_reply = |o: &Output| matches!(o, Output::Reply(c, _) if *c == conn);
    assert!(position(&outputs, is_record) < position(&outputs, is_reply));
}

#[test]
fn a_flagged_command_waits_for_an_answer_with_its_id_and_revision() {
    let mut rig = Rig::new();
    let (conn, id) = rig.hold();
    // Other ids, and a second answer, change nothing.
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(id + 1),
        revision: Num(1),
        decision: Choice::Allow,
    });
    assert!(outputs.is_empty());
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Allow,
    });
    assert_eq!(reply(&outputs, conn), Some(Reply::allow()));
    assert_eq!(records(&outputs), [(Outcome::Allowed, "")]);
    let again = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Deny,
    });
    assert!(again.is_empty());

    let (conn, id) = rig.hold();
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Deny,
    });
    assert_eq!(reply(&outputs, conn), denied(Reason::DeniedByUser));
}

#[test]
fn an_answer_for_one_held_call_leaves_the_other_held() {
    let mut rig = Rig::new();
    let (first, first_id) = rig.hold();
    let (second, second_id) = rig.hold();
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(second_id),
        revision: Num(1),
        decision: Choice::Allow,
    });
    assert_eq!(reply(&outputs, second), Some(Reply::allow()));
    assert_eq!(reply(&outputs, first), None);
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(first_id),
        revision: Num(1),
        decision: Choice::Deny,
    });
    assert_eq!(reply(&outputs, first), denied(Reason::DeniedByUser));
}

#[test]
fn the_held_frame_carries_the_findings() {
    let mut rig = Rig::new();
    let (_, outputs) = rig.call(FLAGGED);
    let Some(Output::Desktop(ToDesktop::Held(fields))) = outputs
        .iter()
        .find(|o| matches!(o, Output::Desktop(ToDesktop::Held(_))))
    else {
        panic!("no held frame");
    };
    assert_eq!(fields.revision, 1);
    assert_eq!(fields.command, FLAGGED);
    assert_eq!(fields.findings[0].rule, "recursive-delete");
}

#[test]
fn an_answer_for_an_older_revision_denies() {
    let mut rig = Rig::new();
    rig.desktop(policy(2));
    let (conn, id) = rig.hold();
    let outputs = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Allow,
    });
    assert_eq!(reply(&outputs, conn), denied(Reason::PolicyChanged));
    assert!(outputs.iter().any(|o| matches!(
        o,
        Output::Desktop(ToDesktop::Cancelled {
            reason: "policy-changed",
            ..
        })
    )));
    assert_eq!(records(&outputs), [(Outcome::Denied, "policy-changed")]);
}

#[test]
fn a_new_revision_ends_held_calls() {
    let mut rig = Rig::new();
    let (conn, id) = rig.hold();
    let outputs = rig.desktop(policy(2));
    assert_eq!(reply(&outputs, conn), denied(Reason::PolicyChanged));
    // The approval of revision 1 that arrives after is dropped.
    let late = rig.desktop(FromDesktop::Answer {
        id: Num(id),
        revision: Num(1),
        decision: Choice::Allow,
    });
    assert!(late.is_empty());
}

#[test]
fn a_verdict_of_a_replaced_snapshot_is_checked_again() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    let Some(Output::Evaluate {
        id,
        policy: old,
        command,
    }) = outputs.into_iter().next()
    else {
        panic!("no evaluation");
    };
    rig.desktop(policy(2));
    let verdict = old.check(&command);
    rig.core.evaluated(rig.now, id, 1, Ok(&verdict));
    let outputs = rig.core.take();
    assert_eq!(reply(&outputs, conn), None);
    let Some(Output::Evaluate { policy: new, .. }) = outputs.first() else {
        panic!("not checked again");
    };
    assert_eq!(new.revision.get(), 2);
    let outputs = rig.work(outputs);
    assert_eq!(reply(&outputs, conn), Some(Reply::allow()));
}

#[test]
fn fifteen_seconds_without_a_frame_ends_the_broker() {
    let mut rig = Rig::new();
    let (held_conn, _) = rig.hold();
    assert!(
        rig.advance(LOSS.checked_sub(Duration::from_millis(1)).unwrap())
            .is_empty()
    );
    let outputs = rig.advance(Duration::from_millis(1));
    assert_eq!(exit(&outputs), Some(Exit::Error("heartbeat-lost")));
    // A held call gets no verdict: its check sees the socket close and
    // denies. New calls get nothing either.
    assert_eq!(reply(&outputs, held_conn), None);
    let (_, outputs) = rig.request(check(&key(1), CLEAN));
    assert!(outputs.is_empty());
    assert!(rig.core.exited());
}

#[test]
fn a_frame_read_after_the_loss_deadline_does_not_revive_the_broker() {
    let mut rig = Rig::new();
    let (held_conn, _) = rig.hold();
    rig.now += LOSS;
    let outputs = rig.desktop(FromDesktop::Heartbeat {
        seq: Num(1),
        revision: Num(1),
    });
    assert_eq!(exit(&outputs), Some(Exit::Error("heartbeat-lost")));
    assert_eq!(reply(&outputs, held_conn), None);
    assert!(rig.core.exited());
}

/// The call's `Evaluate`, run as the worker would, without handing the
/// result back.
fn evaluate(outputs: Vec<Output>) -> (u64, u64, Verdict) {
    outputs
        .into_iter()
        .find_map(|output| match output {
            Output::Evaluate {
                id,
                policy,
                command,
            } => Some((id, policy.revision.get(), policy.check(&command))),
            _ => None,
        })
        .expect("an evaluation")
}

#[test]
fn a_clean_verdict_at_the_evaluation_deadline_denies() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    let (id, revision, verdict) = evaluate(outputs);
    // No tick runs between the deadline and the result.
    rig.now += EVALUATION;
    rig.core.evaluated(rig.now, id, revision, Ok(&verdict));
    let outputs = rig.core.take();
    assert_eq!(reply(&outputs, conn), denied(Reason::CheckTimeout));
    assert_eq!(records(&outputs), [(Outcome::Denied, "check-timeout")]);
}

#[test]
fn a_clean_verdict_at_the_loss_deadline_gives_no_allow() {
    let mut rig = Rig::new();
    rig.advance(LOSS.checked_sub(Duration::from_secs(1)).unwrap());
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    let (id, revision, verdict) = evaluate(outputs);
    rig.now += Duration::from_secs(1);
    rig.core.evaluated(rig.now, id, revision, Ok(&verdict));
    let outputs = rig.core.take();
    assert_eq!(exit(&outputs), Some(Exit::Error("heartbeat-lost")));
    assert_eq!(reply(&outputs, conn), None);
}

#[test]
fn a_probe_at_the_loss_deadline_gives_no_allow() {
    let mut rig = Rig::new();
    rig.now += LOSS;
    let (conn, outputs) = rig.request(Request::Probe {
        protocol: Num(PROTOCOL),
        agent: key(1),
        session: None,
    });
    assert_eq!(exit(&outputs), Some(Exit::Error("heartbeat-lost")));
    assert_eq!(reply(&outputs, conn), None);
}

fn asks_for_a_helper_check(outputs: &[Output]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, Output::CheckHelper))
        .count()
}

fn beat(rig: &mut Rig, seq: u64) -> Vec<Output> {
    rig.desktop(FromDesktop::Heartbeat {
        seq: Num(seq),
        revision: Num(1),
    })
}

#[test]
fn a_helper_comparison_that_never_finishes_ends_the_broker() {
    let mut rig = Rig::new();
    rig.helper_stalled = true;
    let (held_conn, _) = rig.hold();
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 1)), 1);
    // The desktop keeps sending heartbeats, so only the comparison is late.
    let step = Duration::from_secs(1);
    for second in 2..6 {
        rig.now += step;
        assert_eq!(asks_for_a_helper_check(&beat(&mut rig, second)), 0);
        assert!(rig.advance(Duration::ZERO).is_empty());
    }
    rig.now += step.checked_sub(Duration::from_millis(1)).unwrap();
    assert!(rig.advance(Duration::ZERO).is_empty());
    let outputs = rig.advance(Duration::from_millis(1));
    assert_eq!(exit(&outputs), Some(Exit::Error("helper-changed")));
    assert_eq!(reply(&outputs, held_conn), None);
    assert!(rig.core.exited());
}

#[test]
fn a_finished_helper_comparison_clears_the_deadline_and_the_next_heartbeat_asks_again() {
    let mut rig = Rig::new();
    rig.helper_stalled = true;
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 1)), 1);
    rig.core.helper_checked(rig.now);
    rig.now += HELPER_CHECK;
    assert!(rig.advance(Duration::ZERO).is_empty());
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 2)), 1);
}

#[test]
fn a_close_at_the_hold_deadline_ends_the_call_with_its_own_reason() {
    let mut rig = Rig::new();
    let (conn, _) = rig.hold();
    // Heartbeats keep the broker up while the call waits.
    for seq in 1..30 {
        rig.now += Duration::from_secs(10);
        beat(&mut rig, seq);
    }
    rig.now += Duration::from_secs(10);
    // The close is dequeued before any timer tick.
    rig.core.closed(rig.now, conn);
    let outputs = rig.core.take();
    assert_eq!(records(&outputs), [(Outcome::Denied, "no-answer")]);
    assert_eq!(reply(&outputs, conn), denied(Reason::NoAnswer));
}

#[test]
fn a_report_at_the_helper_deadline_still_ends_the_broker() {
    for late in [HELPER_CHECK, HELPER_CHECK + Duration::from_millis(1)] {
        let mut rig = Rig::new();
        rig.helper_stalled = true;
        let (held_conn, _) = rig.hold();
        assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 1)), 1);
        // The report is dequeued before any timer tick.
        rig.now += late;
        rig.core.helper_checked(rig.now);
        let outputs = rig.core.take();
        assert_eq!(
            exit(&outputs),
            Some(Exit::Error("helper-changed")),
            "{late:?}"
        );
        assert_eq!(reply(&outputs, held_conn), None);
        assert!(rig.core.exited());
    }
}

#[test]
fn a_report_just_before_the_helper_deadline_clears_the_pending_check() {
    let mut rig = Rig::new();
    rig.helper_stalled = true;
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 1)), 1);
    rig.now += HELPER_CHECK.checked_sub(Duration::from_millis(1)).unwrap();
    rig.core.helper_checked(rig.now);
    assert!(rig.core.take().is_empty());
    // Cleared: nothing expires 1 ms later, and the next heartbeat asks again.
    assert!(rig.advance(Duration::from_millis(1)).is_empty());
    assert!(!rig.core.exited());
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 2)), 1);
}

#[test]
fn a_clean_verdict_at_the_helper_deadline_gives_no_allow() {
    let mut rig = Rig::new();
    rig.helper_stalled = true;
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    let (id, revision, verdict) = evaluate(outputs);
    assert_eq!(asks_for_a_helper_check(&beat(&mut rig, 1)), 1);
    rig.now += HELPER_CHECK;
    rig.core.evaluated(rig.now, id, revision, Ok(&verdict));
    let outputs = rig.core.take();
    assert_eq!(exit(&outputs), Some(Exit::Error("helper-changed")));
    assert_eq!(reply(&outputs, conn), None);
}

#[test]
fn a_heartbeat_resets_the_loss_deadline() {
    let mut rig = Rig::new();
    rig.advance(Duration::from_secs(10));
    let outputs = rig.desktop(FromDesktop::Heartbeat {
        seq: Num(1),
        revision: Num(1),
    });
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::Heartbeat { seq: 1 })
    ));
    assert!(matches!(outputs[1], Output::CheckHelper));
    assert!(rig.advance(Duration::from_secs(14)).is_empty());
    assert_eq!(rig.core.next_deadline(), rig.now + Duration::from_secs(1));
    assert_eq!(
        exit(&rig.advance(Duration::from_secs(1))),
        Some(Exit::Error("heartbeat-lost"))
    );
}

#[test]
fn the_17th_held_call_is_denied() {
    let mut rig = Rig::new();
    let slots: Vec<(ConnId, u64)> = (0..MAX_HELD).map(|_| rig.hold()).collect();
    assert_eq!(slots.len(), 16);
    let (conn, outputs) = rig.call(FLAGGED);
    assert_eq!(reply(&outputs, conn), denied(Reason::TooManyHeld));
    assert_eq!(held(&outputs), None);
    // A clean call still runs, and an answer frees a slot.
    let (conn, outputs) = rig.call(CLEAN);
    assert_eq!(reply(&outputs, conn), Some(Reply::allow()));
    rig.desktop(FromDesktop::Answer {
        id: Num(slots[0].1),
        revision: Num(1),
        decision: Choice::Deny,
    });
    rig.hold();
}

#[test]
fn the_fifth_queued_call_of_one_agent_is_denied() {
    let mut rig = Rig::new();
    let mut evaluations = Vec::new();
    for _ in 0..MAX_PER_AGENT {
        let (_, outputs) = rig.request(check(&key(1), CLEAN));
        evaluations.extend(outputs);
    }
    assert_eq!(evaluations.len(), 1, "one evaluation at a time");
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    assert_eq!(reply(&outputs, conn), denied(Reason::AgentBusy));
    // Another agent is not held up by the first one's limit.
    rig.desktop(register(&key(2)));
    let (conn, outputs) = rig.request(check(&key(2), CLEAN));
    assert_eq!(reply(&outputs, conn), None);
    let outputs = rig.work(evaluations);
    assert_eq!(
        outputs
            .iter()
            .filter(|o| matches!(
                o,
                Output::Reply(
                    _,
                    Reply::Verdict {
                        decision: Choice::Allow,
                        ..
                    }
                )
            ))
            .count(),
        5
    );
}

#[test]
fn agents_take_turns_at_the_worker() {
    let mut rig = Rig::new();
    rig.desktop(register(&key(2)));
    let mut first = Vec::new();
    for _ in 0..3 {
        first.extend(rig.request(check(&key(1), CLEAN)).1);
    }
    let (b, _) = rig.request(check(&key(2), CLEAN));
    let mut order = Vec::new();
    let mut pending = first;
    while let Some(Output::Evaluate {
        id,
        policy,
        command,
    }) = pending.pop()
    {
        let verdict = policy.check(&command);
        rig.core.evaluated(rig.now, id, 1, Ok(&verdict));
        for output in rig.core.take() {
            match output {
                Output::Reply(conn, _) => order.push(conn),
                evaluate @ Output::Evaluate { .. } => pending.push(evaluate),
                _ => {}
            }
        }
    }
    // Agent 1 queued its second call before agent 2 arrived; after that
    // they alternate.
    assert_eq!(order, [1, 2, b, 3]);
}

#[test]
fn refusals_before_evaluation() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.request(check(&key(9), CLEAN));
    assert_eq!(reply(&outputs, conn), denied(Reason::UnknownAgent));
    assert_eq!(records(&outputs), [(Outcome::Denied, "unknown-agent")]);
    let mut wrong_session = check(&key(1), CLEAN);
    if let Request::Check { session, .. } = &mut wrong_session {
        *session = Some(key(3));
    }
    let (conn, outputs) = rig.request(wrong_session);
    assert_eq!(reply(&outputs, conn), denied(Reason::UnknownAgent));
    let mut future = check(&key(1), CLEAN);
    if let Request::Check { protocol, .. } = &mut future {
        *protocol = Num(2);
    }
    let (conn, outputs) = rig.request(future);
    assert_eq!(reply(&outputs, conn), denied(Reason::ProtocolMismatch));

    let mut core = Core::new(Instant::now(), hello());
    core.desktop(Instant::now(), FromDesktop::Hello { protocol: Num(1) });
    core.desktop(Instant::now(), register(&key(1)));
    core.take();
    let now = Instant::now();
    core.request(now, now, 1, check(&key(1), CLEAN));
    assert_eq!(reply(&core.take(), 1), denied(Reason::PolicyUnavailable));
}

#[test]
fn a_probe_answers_for_a_registered_agent() {
    let mut rig = Rig::new();
    let probe = |agent: Key| Request::Probe {
        protocol: Num(PROTOCOL),
        agent,
        session: None,
    };
    let (conn, outputs) = rig.request(probe(key(1)));
    assert_eq!(reply(&outputs, conn), Some(Reply::allow()));
    assert!(
        outputs
            .iter()
            .any(|o| matches!(o, Output::Desktop(ToDesktop::Probe { .. })))
    );
    let (conn, outputs) = rig.request(probe(key(2)));
    assert_eq!(reply(&outputs, conn), denied(Reason::UnknownAgent));
}

#[test]
fn deadlines_end_calls() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    assert!(
        rig.advance(EVALUATION.checked_sub(Duration::from_millis(1)).unwrap())
            .is_empty()
    );
    let late = rig.advance(Duration::from_millis(1));
    assert_eq!(reply(&late, conn), denied(Reason::CheckTimeout));
    // A result after the deadline is dropped.
    assert_eq!(reply(&rig.work(outputs), conn), None);
    let (conn, id) = rig.hold();
    for _ in 0..(HOLD.as_secs() / 10) {
        rig.desktop(FromDesktop::Heartbeat {
            seq: Num(1),
            revision: Num(1),
        });
        let outputs = rig.advance(Duration::from_secs(10));
        if let Some(reply) = reply(&outputs, conn) {
            assert_eq!(reply, Reply::deny(Reason::NoAnswer));
            assert!(outputs.iter().any(|o| matches!(
                o,
                Output::Desktop(ToDesktop::Cancelled { reason: "no-answer", id: i }) if *i == id
            )));
            return;
        }
    }
    panic!("no no-answer after {HOLD:?}");
}

#[test]
fn a_failed_evaluation_denies() {
    let mut rig = Rig::new();
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    let Some(Output::Evaluate { id, .. }) = outputs.first() else {
        panic!("no evaluation");
    };
    rig.core
        .evaluated(rig.now, *id, 1, Err(CheckFailure::Failed));
    assert_eq!(reply(&rig.core.take(), conn), denied(Reason::CheckFailed));
}

#[test]
fn a_gone_client_gets_no_verdict_and_frees_its_slot() {
    let mut rig = Rig::new();
    let held: Vec<(ConnId, u64)> = (0..MAX_HELD).map(|_| rig.hold()).collect();
    rig.core.closed(rig.now, held[0].0);
    let outputs = rig.core.take();
    assert_eq!(reply(&outputs, held[0].0), None);
    assert_eq!(records(&outputs), [(Outcome::Denied, "client-gone")]);
    rig.hold();
}

#[test]
fn unregister_ends_the_agents_calls() {
    let mut rig = Rig::new();
    let (conn, _) = rig.hold();
    let outputs = rig.desktop(FromDesktop::Unregister { agent: key(1) });
    assert_eq!(reply(&outputs, conn), denied(Reason::AgentEnded));
    let (conn, outputs) = rig.request(check(&key(1), CLEAN));
    assert_eq!(reply(&outputs, conn), denied(Reason::UnknownAgent));
}

#[test]
fn registrations_stop_at_256_agents() {
    let mut rig = Rig::new();
    for n in 2..=255_u8 {
        rig.desktop(register(&Key::new(&format!("{n:032x}")).unwrap()));
    }
    let last = Key::new(&format!("{:032x}", 256)).unwrap();
    let outputs = rig.desktop(register(&last));
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::Registered { .. })
    ));
    let extra = Key::new(&format!("{:032x}", 257)).unwrap();
    let outputs = rig.desktop(register(&extra));
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::RegisterRefused {
            reason: "too-many-agents",
            ..
        })
    ));
    // Registering an agent again is not a new agent.
    let outputs = rig.desktop(register(&key(1)));
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::Registered { .. })
    ));
}

#[test]
fn revisions_must_rise_and_heartbeats_must_name_the_current_one() {
    let mut rig = Rig::new();
    assert_eq!(
        exit(&rig.desktop(policy(1))),
        Some(Exit::Error("protocol-error"))
    );
    let mut rig = Rig::new();
    let outputs = rig.desktop(FromDesktop::Heartbeat {
        seq: Num(1),
        revision: Num(2),
    });
    assert_eq!(exit(&outputs), Some(Exit::Error("protocol-error")));
    let mut rig = Rig::new();
    let bad = FromDesktop::Policy {
        revision: Num(2),
        active: true,
        allow: vec!["*".to_owned()],
        deny: Vec::new(),
    };
    assert_eq!(exit(&rig.desktop(bad)), Some(Exit::Error("protocol-error")));
}

#[test]
fn the_spool_drains_after_bound_after_an_ack_and_every_12th_heartbeat() {
    let mut rig = Rig::new();
    rig.core.bound("/s.sock".to_owned());
    let outputs = rig.core.take();
    assert!(matches!(
        outputs[0],
        Output::Desktop(ToDesktop::Bound { .. })
    ));
    assert!(matches!(outputs[1], Output::Drain));
    let epoch = key(7);
    let record = Record {
        e: epoch.clone(),
        n: 3,
        a: None,
        t: 0,
        r: "no-broker".to_owned(),
        d: None,
    };
    rig.core.drained(Some(Batch {
        epoch: epoch.clone(),
        records: vec![record],
        dropped: Some(0),
        upto: 3,
    }));
    assert!(matches!(
        rig.core.take()[0],
        Output::Desktop(ToDesktop::Spooled { upto: 3, .. })
    ));
    let outputs = rig.desktop(FromDesktop::SpoolAck {
        epoch: epoch.clone(),
        upto: Num(3),
    });
    assert!(matches!(outputs[0], Output::Acknowledge { upto: 3, .. }));
    rig.core.acknowledged(Some(true));
    assert!(matches!(rig.core.take()[0], Output::Drain));
    rig.core.drained(None);
    rig.core.take();
    let mut drains = 0;
    for seq in 1..=24 {
        let outputs = rig.desktop(FromDesktop::Heartbeat {
            seq: Num(seq),
            revision: Num(1),
        });
        if outputs.iter().any(|o| matches!(o, Output::Drain)) {
            drains += 1;
            assert_eq!(seq % DRAIN_EVERY, 0);
            rig.core.drained(None);
        }
    }
    assert_eq!(drains, 2);
    let outputs = rig.desktop(FromDesktop::SpoolAck {
        epoch,
        upto: Num(3),
    });
    assert_eq!(exit(&outputs), Some(Exit::Error("protocol-error")));
}

#[test]
fn property_every_call_ends_once_and_counts_return_to_zero() {
    let mut rng = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let mut rig = Rig::new();
    rig.desktop(register(&key(2)));
    let mut ends = HashMap::<ConnId, usize>::new();
    let mut evaluations = Vec::new();
    let mut revision = 1;
    let count = |outputs: &[Output], ends: &mut HashMap<ConnId, usize>| {
        for output in outputs {
            if let Output::Reply(conn, _) = output {
                *ends.entry(*conn).or_default() += 1;
            }
        }
    };
    for _ in 0..5000 {
        let outputs = match next(7) {
            0 | 1 => {
                let agent = key(u8::try_from(1 + next(2)).unwrap());
                let command = if next(2) == 0 { CLEAN } else { FLAGGED };
                rig.request(check(&agent, command)).1
            }
            2 if !evaluations.is_empty() => {
                let Output::Evaluate {
                    id,
                    policy,
                    command,
                } = evaluations.remove(0)
                else {
                    unreachable!()
                };
                let verdict = policy.check(&command);
                rig.core
                    .evaluated(rig.now, id, policy.revision.get(), Ok(&verdict));
                rig.core.take()
            }
            3 => rig.desktop(FromDesktop::Answer {
                id: Num(1 + next(rig.core.next_id)),
                revision: Num(revision),
                decision: if next(2) == 0 {
                    Choice::Allow
                } else {
                    Choice::Deny
                },
            }),
            4 => {
                rig.core.closed(rig.now, 1 + next(rig.next_conn));
                rig.core.take()
            }
            5 if next(20) == 0 => {
                revision += 1;
                rig.desktop(policy(revision))
            }
            _ => {
                rig.desktop(FromDesktop::Heartbeat {
                    seq: Num(1),
                    revision: Num(revision),
                });
                rig.advance(Duration::from_millis(next(400)))
            }
        };
        count(&outputs, &mut ends);
        evaluations.extend(
            outputs
                .into_iter()
                .filter(|o| matches!(o, Output::Evaluate { .. })),
        );
        assert!(rig.core.held <= MAX_HELD);
        assert!(rig.core.busy.values().all(|n| *n <= MAX_PER_AGENT));
        assert!(evaluations.len() <= 1, "one evaluation at a time");
        assert!(!rig.core.exited());
    }
    assert!(ends.values().all(|n| *n == 1), "a call ended twice");
    // Let every deadline pass with heartbeats: nothing stays open.
    for _ in 0..40 {
        rig.desktop(FromDesktop::Heartbeat {
            seq: Num(1),
            revision: Num(revision),
        });
        let outputs = rig.advance(Duration::from_secs(10));
        count(&outputs, &mut ends);
    }
    assert!(ends.values().all(|n| *n == 1));
    assert!(rig.core.calls.is_empty());
    assert_eq!(rig.core.held, 0);
    assert!(rig.core.busy.is_empty());
    assert!(rig.core.queues.is_empty() && rig.core.order.is_empty());
}

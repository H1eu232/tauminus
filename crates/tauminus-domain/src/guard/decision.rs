// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a verdict means for the two callers of the guard: a pane, where a
//! person is at the keyboard, and an agent's tool call, where nobody is
//! (ADR 0006 amendment, ADR 0045, plan decision D34). The two map a failed
//! check differently on purpose: the pane asks, the agent is denied.

use std::fmt;

use super::{Rule, Verdict};

/// Which revision of a host's policy a verdict was made with. It starts at
/// [`PolicyRevision::FIRST`] and only grows: each change of the host's
/// effective policy takes the next one, so an approval bound to one
/// revision never applies to another policy (27-R5).
///
/// It has no `Default`: a host with no stored revision is at
/// [`PolicyRevision::FIRST`] by name, never by a silent default.
///
/// ```compile_fail
/// let _ = tauminus_domain::PolicyRevision::default();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolicyRevision(u64);

impl PolicyRevision {
    /// The revision of a host whose policy never changed. The broker holds
    /// 0 before its first policy, so a real revision is at least 1.
    pub const FIRST: Self = Self(1);
    /// 2^53 - 1. Numbers on the guard wire stay below 2^53, so any JSON
    /// reader reads them exactly (ADR 0045). It is also the one bound a
    /// saved file is held to: a file loads with any revision up to it, and
    /// no change hands out a revision past it, so whatever a change saves
    /// loads again.
    pub const MAX: Self = Self((1 << 53) - 1);

    /// `None` for 0 or above [`PolicyRevision::MAX`].
    pub fn new(value: u64) -> Option<Self> {
        (Self::FIRST.0..=Self::MAX.0)
            .contains(&value)
            .then_some(Self(value))
    }

    pub fn get(self) -> u64 {
        self.0
    }

    /// The revision after this one, or `None` at [`PolicyRevision::MAX`].
    /// It never wraps or saturates: either would hand out a revision twice,
    /// and an approval of the old policy would hold for the new one.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        Self::new(self.0 + 1)
    }
}

impl fmt::Display for PolicyRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How much a verdict asks of the user, from least to most.
///
/// It has no `Default`: a default of `Clean` would let a verdict built
/// field by field run without a question.
///
/// ```compile_fail
/// let _ = tauminus_domain::VerdictClass::default();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VerdictClass {
    /// No finding: the line runs without a question.
    Clean,
    /// At least one finding, every part read: the confirm dialog.
    Ask,
    /// Part of the line could not be read (`unreadable`), so the guard
    /// cannot say what it runs: the confirm dialog.
    Unread,
    /// A finding of any kind on a host tagged `prod`: the dialog that asks
    /// for the typed host name (ADR 0006 amendment, plan decision D31).
    HighImpact,
}

impl VerdictClass {
    /// The class of a verdict with `findings`. O(f) for f ≤ 64 findings.
    pub fn of(findings: &[super::Finding], prod: bool) -> Self {
        if findings.is_empty() {
            Self::Clean
        } else if prod {
            Self::HighImpact
        } else if findings.iter().any(|f| f.rule == Rule::Unreadable) {
            Self::Unread
        } else {
            Self::Ask
        }
    }

    /// A stable name for the view and for tests.
    pub fn id(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Ask => "ask",
            Self::Unread => "unread",
            Self::HighImpact => "high-impact",
        }
    }
}

/// Why a check gave no verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFailure {
    /// The evaluation failed or panicked.
    Failed,
    /// The evaluation ran past its deadline.
    TimedOut,
    /// No policy for the host could be read.
    PolicyUnavailable,
}

/// Why an agent's call is denied. Each id is the reason the agent prints
/// (ADR 0045, "Every failure the helper can see denies").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    CheckFailed,
    CheckTimeout,
    PolicyUnavailable,
    /// The verdict was made with another revision than the current one.
    PolicyChanged,
    /// The command ends inside a quote, a here-document or a continued
    /// line, so the shell would read part of it as something else.
    Incomplete,
}

impl DenyReason {
    pub fn id(self) -> &'static str {
        match self {
            Self::CheckFailed => "check-failed",
            Self::CheckTimeout => "check-timeout",
            Self::PolicyUnavailable => "policy-unavailable",
            Self::PolicyChanged => "policy-changed",
            Self::Incomplete => "incomplete",
        }
    }
}

impl From<CheckFailure> for DenyReason {
    fn from(failure: CheckFailure) -> Self {
        match failure {
            CheckFailure::Failed => Self::CheckFailed,
            CheckFailure::TimedOut => Self::CheckTimeout,
            CheckFailure::PolicyUnavailable => Self::PolicyUnavailable,
        }
    }
}

impl fmt::Display for DenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// What happens to a command after its check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// It runs with no question.
    Allow,
    /// A person decides, in the dialog the class names. For an agent this
    /// is a held call.
    Ask(VerdictClass),
    /// It does not run, and the agent prints the reason.
    Deny(DenyReason),
}

/// The pane's decision. A failed check asks, as a finding does: a person is
/// at the keyboard and sees the dialog before Enter reaches the host. It
/// asks as for an unread line, so on a `prod` host it wants the typed host
/// name. An incomplete line with no finding is allowed here: the pane keeps
/// it and checks it again with the next line. O(f) for f ≤ 64 findings.
pub fn pane_decision(result: Result<&Verdict, CheckFailure>, prod: bool) -> Decision {
    match result {
        Err(_) if prod => Decision::Ask(VerdictClass::HighImpact),
        Err(_) => Decision::Ask(VerdictClass::Unread),
        Ok(verdict) if clean(verdict) => Decision::Allow,
        // A finding under a `Clean` class asks as the findings would.
        Ok(verdict) => Decision::Ask(verdict.class.max(VerdictClass::of(&verdict.findings, prod))),
    }
}

/// The agent path's decision. Every failure denies, as does a verdict made
/// with a revision other than `current` and an incomplete command: no
/// person stands between the agent and the host (27-R5). A verdict with a
/// finding becomes a held call. O(f) for f ≤ 64 findings.
pub fn agent_decision(result: Result<&Verdict, CheckFailure>, current: PolicyRevision) -> Decision {
    match result {
        Err(failure) => Decision::Deny(failure.into()),
        Ok(verdict) if verdict.revision != current => Decision::Deny(DenyReason::PolicyChanged),
        Ok(verdict) if verdict.incomplete => Decision::Deny(DenyReason::Incomplete),
        Ok(verdict) if clean(verdict) => Decision::Allow,
        Ok(verdict) => Decision::Ask(
            verdict
                .class
                .max(VerdictClass::of(&verdict.findings, false)),
        ),
    }
}

/// Whether `verdict` lets its line run: class `Clean` and no finding, so a
/// verdict whose class disagrees with its findings asks. O(1).
fn clean(verdict: &Verdict) -> bool {
    verdict.class == VerdictClass::Clean && verdict.findings.is_empty()
}

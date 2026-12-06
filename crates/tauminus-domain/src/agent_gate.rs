// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The rule of the send gate (spec 9.1-R9, 9.1-R10, ADR 0038 "No input
//! without the user's say"): whether input Tauminus did not take from the
//! user for this session, such as a snippet, a broadcast, a trigger send or
//! a startup command, may go into an agent now.
//!
//! The rule reads the agent's status as it is at the moment of sending and
//! nothing else. A session the user confirmed for one send is the caller's
//! to let through; this rule does not know of confirmations.
//!
//! Refused, in this order, so the reason names the strongest one:
//!
//! 1. Needs input, also when only weak evidence suggests it and also when
//!    the status is stale: an unattended keystroke must never answer a
//!    permission request.
//! 2. A stale status: a lost link or a journal gap, so the status may be
//!    cached.
//! 3. Starting and Unknown: nothing reliable says what the agent does.
//! 4. A status only screen rules gave: screen inference explains a status
//!    but carries no authority to send input (ADR 0038).
//!
//! O(1).

use crate::agent_status::{Activity, AgentState, Source};

/// Why the gate refused to send into an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// The agent waits for the user.
    NeedsInput,
    /// Evidence may have been missed: the status may be cached.
    Stale,
    /// The launch has not confirmed it is ready.
    Starting,
    /// Not enough reliable data, also after the agent exited.
    Unknown,
    /// Only screen rules gave the status.
    Inferred,
}

impl Refusal {
    /// The reason as the skipped list shows it.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NeedsInput => "the agent is waiting for your input",
            Self::Stale => "the agent's status may be out of date",
            Self::Starting => "the agent has not confirmed it is ready",
            Self::Unknown => "the agent's status is unknown",
            Self::Inferred => "the agent's status is read from its screen only",
        }
    }
}

/// Whether input may go into an agent whose status is `state` now.
///
/// A Hook status is advisory: it comes from the hook journal, which is written by
/// the same user as the agent and by every program that holds the launch key, and
/// OSC 7501 comes through the pane's tty (ADR 0038). `Ok` here is what those
/// sources say, not proof that the agent is ready, and it must not by itself
/// unlock an unattended send once a send path calls this: that needs a source the
/// agent cannot write.
///
/// # Errors
/// The [`Refusal`] the module's order gives first.
pub const fn check(state: &AgentState) -> Result<(), Refusal> {
    match state.activity() {
        Activity::NeedsInput => return Err(Refusal::NeedsInput),
        _ if state.is_stale() => return Err(Refusal::Stale),
        Activity::Starting => return Err(Refusal::Starting),
        Activity::Unknown => return Err(Refusal::Unknown),
        Activity::Working | Activity::Idle => {}
    }
    match state.source() {
        // Both are written by the agent's own channels (the launch key in its
        // environment, the pane's tty): advisory, and no proof against a
        // program that runs as the same user (ADR 0038).
        Some(Source::Hook | Source::Osc7501) => Ok(()),
        Some(Source::Screen | Source::Weak | Source::Process) | None => Err(Refusal::Inferred),
    }
}

#[cfg(test)]
mod tests;

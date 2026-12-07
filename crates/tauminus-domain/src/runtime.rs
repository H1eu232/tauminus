// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtimes and the identity of a persistent session (spec 1-R5, 1-R6,
//! 1-R13, 1-R15, ADR 0044).
//!
//! A persistent session is named by [`SessionKey`]: the host, the runtime
//! instance and the id the runtime gave the session. The session's name, its
//! windows and the agent CLI's conversation id ([`AgentRef`]) are not part of
//! it, so renaming creates no copy and a conversation id never identifies a
//! terminal. [`SessionId`](crate::SessionId) stays the id of a live stream.
//!
//! A plain terminal has no key: nothing outlives its tab.

use std::fmt;

use thiserror::Error;

use crate::project::HostRef;

/// Longest instance text, runtime id and agent reference, in bytes.
const MAX_INSTANCE: usize = 128;
const MAX_RUNTIME_ID: usize = 64;
/// Longest agent conversation id.
pub const MAX_AGENT_REF: usize = 256;
/// Longest Herdr core id.
const MAX_CORE_ID: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RuntimeError {
    #[error("a runtime instance reads tmux:<pid>:<start time> or herdr:<core id>, not {0:?}")]
    Instance(String),
    #[error("a Herdr core id is 1 to {MAX_CORE_ID} letters, digits, '-', '_' or '.'")]
    CoreId,
    #[error("a runtime session id is 1 to {MAX_RUNTIME_ID} characters with no space or control")]
    RuntimeId,
    #[error("an agent reference is 1 to {MAX_AGENT_REF} characters with no control character")]
    AgentRef,
}

/// How a session's process is kept (spec 1-R6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeKind {
    /// A shell or SSH directly. Dies with its tab, so it has no [`SessionKey`].
    Plain,
    Tmux,
    Herdr,
}

/// One start of a runtime on a host (ADR 0044). A runtime that keeps its
/// sessions across a restart keeps its instance.
///
/// tmux: `tmux:<server pid>:<server start time>`. Herdr: `herdr:<core id>`.
/// Opaque to the UI, which compares two for equality and prints them only in
/// Session info.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeInstance {
    kind: RuntimeKind,
    text: String,
}

impl RuntimeInstance {
    /// An open plain agent's process-local identity. Stored runtime sessions
    /// cannot parse this value: a plain PTY cannot be restored or reattached.
    #[must_use]
    pub fn plain_agent(token: &crate::agent_launch::LaunchToken) -> Self {
        Self {
            kind: RuntimeKind::Plain,
            text: format!("plain:{}", token.as_str()),
        }
    }

    /// The instance of a tmux server, from `#{pid} #{start_time}`.
    #[must_use]
    pub fn tmux(pid: u32, start_time: u64) -> Self {
        Self {
            kind: RuntimeKind::Tmux,
            text: format!("tmux:{pid}:{start_time}"),
        }
    }

    /// The instance of a Herdr core, from its permanent random id. O(n).
    ///
    /// # Errors
    /// [`RuntimeError::CoreId`] for an empty, long or odd id.
    pub fn herdr(core_id: &str) -> Result<Self, RuntimeError> {
        let valid = !core_id.is_empty()
            && core_id.len() <= MAX_CORE_ID
            && core_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if valid {
            Ok(Self {
                kind: RuntimeKind::Herdr,
                text: format!("herdr:{core_id}"),
            })
        } else {
            Err(RuntimeError::CoreId)
        }
    }

    /// Reads a stored instance. O(n).
    ///
    /// # Errors
    /// [`RuntimeError::Instance`] when the text is neither form.
    pub fn parse(text: &str) -> Result<Self, RuntimeError> {
        let bad = || RuntimeError::Instance(text.chars().take(MAX_INSTANCE).collect());
        if let Some(rest) = text.strip_prefix("tmux:") {
            let (pid, start) = rest.split_once(':').ok_or_else(bad)?;
            let pid = pid.parse::<u32>().map_err(|_| bad())?;
            let start = start.parse::<u64>().map_err(|_| bad())?;
            // Digits only: `+1` and leading zeros would be two spellings.
            let canonical = Self::tmux(pid, start);
            return if canonical.text == text {
                Ok(canonical)
            } else {
                Err(bad())
            };
        }
        match text.strip_prefix("herdr:") {
            Some(id) => Self::herdr(id).map_err(|_| bad()),
            None => Err(bad()),
        }
    }

    #[must_use]
    pub fn kind(&self) -> RuntimeKind {
        self.kind
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for RuntimeInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// The id a runtime gave a session: tmux `$3`, Herdr `t7`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeId(String);

impl RuntimeId {
    /// O(n).
    ///
    /// # Errors
    /// [`RuntimeError::RuntimeId`] for an empty or long id, or one with a
    /// space or control character.
    pub fn parse(text: &str) -> Result<Self, RuntimeError> {
        let valid = !text.is_empty()
            && text.len() <= MAX_RUNTIME_ID
            && !text.chars().any(|c| c.is_control() || c.is_whitespace());
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(RuntimeError::RuntimeId)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The symbols of a Herdr terminal address after its first digit: digits,
/// then consonants but `l` (herdr-core v0.1.22 `terminals.rs`, `SYMBOLS`).
const HERDR_SYMBOLS: &[u8; 30] = b"0123456789bcdfghjkmnpqrstvwxyz";

/// The number of the Herdr terminal at `address`, as herdr-core v0.1.22
/// counts them (`terminals.rs`, `address` and `parse_id`): `t`, a digit 1-9,
/// then symbols of [`HERDR_SYMBOLS`], so `t1`..`t19`, then `t1b`. None for
/// any other text, or a number past `u32`. O(n).
#[must_use]
pub fn herdr_terminal_number(address: &str) -> Option<u32> {
    let rest = address.strip_prefix('t')?.as_bytes();
    let (&first, tail) = rest.split_first()?;
    if !(b'1'..=b'9').contains(&first) {
        return None;
    }
    // Shorter addresses come first: 9 of one digit, 9·30 of two, and so on.
    let mut offset: u64 = 0;
    let mut size: u64 = 9;
    let mut value = u64::from(first - b'1');
    for &byte in tail {
        let digit = HERDR_SYMBOLS.iter().position(|&s| s == byte)?;
        offset = offset.checked_add(size)?;
        size = size.checked_mul(30)?;
        value = value
            .checked_mul(30)?
            .checked_add(u64::try_from(digit).ok()?)?;
    }
    let number = offset.checked_add(value)?.checked_add(1)?;
    u32::try_from(number).ok()
}

/// The identity of a persistent session: host, runtime instance and the id
/// the runtime gave it (1-R13). Equality is equality of the three. The
/// session's name, its windows and its [`AgentRef`] are not in it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionKey {
    pub host: HostRef,
    pub instance: RuntimeInstance,
    pub runtime_id: RuntimeId,
}

impl SessionKey {
    #[must_use]
    pub fn new(host: HostRef, instance: RuntimeInstance, runtime_id: RuntimeId) -> Self {
        Self {
            host,
            instance,
            runtime_id,
        }
    }

    /// The runtime that keeps the session. Never [`RuntimeKind::Plain`].
    #[must_use]
    pub fn kind(&self) -> RuntimeKind {
        self.instance.kind()
    }
}

/// The agent CLI's own conversation id (`claude --resume`, `codex resume`).
/// Stored apart from the session, used only to resume that conversation, and
/// never part of a [`SessionKey`] (1-R15).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentRef(String);

impl AgentRef {
    /// O(n).
    ///
    /// # Errors
    /// [`RuntimeError::AgentRef`] for an empty or long id, or one with a
    /// control character.
    pub fn parse(text: &str) -> Result<Self, RuntimeError> {
        let valid =
            !text.is_empty() && text.len() <= MAX_AGENT_REF && !text.chars().any(char::is_control);
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(RuntimeError::AgentRef)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests;

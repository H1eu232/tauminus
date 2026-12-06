// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What an agent launch is made of before any process starts (spec 9.1,
//! ADR 0037): which agent CLI, and the tokens that tie the launch to the
//! journal and to the guard.

use std::fmt;

use thiserror::Error;

/// An agent CLI Tauminus knows how to launch, or a command the user set up
/// (9.1-R1). Agents are never assumed alike (9.1-R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentCli {
    ClaudeCode,
    Codex,
    OpenCode,
    GeminiCli,
    /// A command the user configured; nothing about it is known.
    Custom,
}

impl AgentCli {
    /// Every kind, in the order the launcher and Settings list them.
    pub const ALL: [Self; 5] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::OpenCode,
        Self::GeminiCli,
        Self::Custom,
    ];

    /// The stable id, as screen rule files and stored settings name it.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::GeminiCli => "gemini-cli",
            Self::Custom => "custom",
        }
    }

    /// The name the user sees.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::GeminiCli => "Gemini CLI",
            Self::Custom => "Custom command",
        }
    }

    /// The command preflight looks for on a host; none for a custom command,
    /// whose executable the user gives.
    #[must_use]
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude"),
            Self::Codex => Some("codex"),
            Self::OpenCode => Some("opencode"),
            Self::GeminiCli => Some("gemini"),
            Self::Custom => None,
        }
    }

    /// O(1).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cli| cli.id() == id)
    }
}

impl fmt::Display for AgentCli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Whether `word` is a path that no shell and no command line splits or
/// expands: absolute, and only letters, digits and `/ . _ + @ : , -`. There is no
/// `=`: GNU `env`, which the remote command line runs a program through, reads a
/// word with one as an assignment and runs the next word from the `PATH`. The
/// executable of an agent and the program of a hook must be one, so neither is
/// resolved through a `PATH` (which may hold the project's own folder) or
/// through `~`, and nothing in it needs quoting. O(n).
#[must_use]
pub fn is_plain_path(word: &str) -> bool {
    word.starts_with('/')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._+@:,-".contains(&b))
}

/// Hex digits in a [`LaunchToken`]: 128 bits.
pub const TOKEN_DIGITS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a launch token is {TOKEN_DIGITS} lower-case hex digits")]
pub struct LaunchTokenError;

/// A 128-bit random token as 32 lower-case hex digits: the agent key in
/// `TAUMINUS_AGENT` and the runtime session token in `TAUMINUS_SESSION`
/// (ADR 0037, ADR 0044, ADR 0045). The guard and the status hook refuse
/// any other shape, so a launch never carries one. It names a launch; it
/// is not a secret.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LaunchToken(String);

impl LaunchToken {
    /// O(n).
    ///
    /// # Errors
    /// [`LaunchTokenError`] unless the text is exactly
    /// [`TOKEN_DIGITS`] of `0-9a-f`.
    pub fn parse(text: &str) -> Result<Self, LaunchTokenError> {
        let valid = text.len() == TOKEN_DIGITS
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(LaunchTokenError)
        }
    }

    /// From 16 random bytes the caller drew.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        use fmt::Write as _;
        let mut text = String::with_capacity(TOKEN_DIGITS);
        for byte in bytes {
            let _ = write!(text, "{byte:02x}");
        }
        Self(text)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LaunchToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests;

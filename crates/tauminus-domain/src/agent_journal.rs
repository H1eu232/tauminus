// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The hook journal of a host (ADR 0037, "One journal per host"): where it
//! lives, its limits, and where a reader resumes after a rotation. The hook
//! that writes it and the reader that tails it share these values.
//!
//! The journal is `~/.local/state/tauminus/agents/events.jsonl`, mode 0600.
//! Its first line is a header with the generation; each other line is one
//! hook event of one agent launch, keyed by `TAUMINUS_AGENT`.

/// The version of the guard helper this app is built with. `tauminus-guard
/// version` prints it, with the protocol number, and the app runs a helper on a
/// host only when both are equal to these (ADR 0045, "Installing and checking
/// the version"). The helper crate and the app share the workspace version.
pub const HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The wire protocol number of the helper. The helper prints it, and the broker
/// frames carry it.
pub const HELPER_PROTOCOL: u64 = 1;
/// Where the helper is installed, after the home folder of the host's user
/// and the version folder: `~/.local/share/tauminus/guard/<version>/` and then
/// this file name (ADR 0045, "Installing and checking the version").
pub const HELPER_FOLDER: &str = ".local/share/tauminus/guard";
/// The helper's file name in its version folder.
pub const HELPER_FILE: &str = "tauminus-guard";

/// The journal's folder, relative to the home folder of the host's user.
pub const FOLDER: &str = ".local/state/tauminus/agents";
/// The current journal file, in [`FOLDER`].
pub const CURRENT: &str = "events.jsonl";
/// The file a rotation moved aside, in [`FOLDER`].
pub const PREVIOUS: &str = "events.jsonl.1";
/// The next generation's file while a rotation writes it, in [`FOLDER`].
pub const NEXT: &str = "events.jsonl.new";
/// Shared by hooks while they write a line, exclusive while a rotation or a
/// repair runs, in [`FOLDER`].
pub const LOCK: &str = "journal.lock";
/// The folder of each agent's sequence file, in [`FOLDER`].
pub const SEQ: &str = "seq";

/// Most bytes of one line, the newline included. A longer line is never
/// written, and a reader drops one it meets.
pub const MAX_LINE: usize = 4096;
/// A journal over this size rotates, on connect or while it is tailed.
pub const ROTATE_AT: u64 = 8 * 1024 * 1024;
/// Most evidence items waiting between the reader and its consumer. A full
/// channel stops the reader, never a hook.
pub const EVIDENCE_CAPACITY: usize = 256;

/// The stream's first line when it continues from the stored position.
pub const START_CONTINUE: &[u8] = b"{\"start\":\"continue\"}\n";
/// The stream's first line when it reads both files from their start.
pub const START_RESTART: &[u8] = b"{\"start\":\"restart\"}\n";
/// Printed once the stream first reached the end of the current file: the
/// lines since the stored position are all read.
pub const CAUGHT_UP: &[u8] = b"{\"caught_up\":true}\n";

/// How far a reader consumed the journal: the generation of the file and the
/// byte offset after the last complete line it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Position {
    pub generation: u64,
    pub offset: u64,
}

/// Where a reader starts, given the generation in the current file's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFrom {
    /// The current file, from this offset.
    Current { offset: u64 },
    /// The previous file from this offset to its end, then the current file
    /// from its start: one rotation passed.
    Previous { offset: u64 },
    /// Both files from their start. Per-agent numbers may restart, so the
    /// host's sessions are stale until their next event.
    Restart,
}

impl ReadFrom {
    /// ADR 0037, "Reading after a rotation": a stored generation equal to the
    /// current one continues; one below reads the previous file first; any
    /// other value, or no position, restarts. O(1).
    #[must_use]
    pub fn plan(stored: Option<Position>, current: u64) -> Self {
        match stored {
            Some(position) if position.generation == current => Self::Current {
                offset: position.offset,
            },
            Some(position) if position.generation.checked_add(1) == Some(current) => {
                Self::Previous {
                    offset: position.offset,
                }
            }
            _ => Self::Restart,
        }
    }
}

#[cfg(test)]
mod tests;

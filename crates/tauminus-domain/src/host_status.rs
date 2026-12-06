// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Host status on three independent axes (spec 2.4, 4.3, 4.6, ADR 0036).
//!
//! Connection, runtime and freshness change on their own: a Connected host can
//! have a runtime that will not start, and a host that is Reconnecting keeps
//! the runtime it last reported. A lost connection makes what was live
//! Cached and every live process Unverifiable; it never says a process
//! exited (spec 2.4-R4, 2.5-R7).

use crate::RuntimeKind;

/// Why a connection failed (spec 4.3-R1). Each class has its own message and
/// action in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    NetworkOrDns,
    Timeout,
    Authentication,
    HostKey,
    ProxyOrJump,
    MissingPermission,
    RuntimeNeedsUpdate,
    UnsupportedPlatform,
}

impl ErrorClass {
    pub const ALL: [Self; 8] = [
        Self::NetworkOrDns,
        Self::Timeout,
        Self::Authentication,
        Self::HostKey,
        Self::ProxyOrJump,
        Self::MissingPermission,
        Self::RuntimeNeedsUpdate,
        Self::UnsupportedPlatform,
    ];

    /// A passing fault retries by itself and shows Reconnecting. Every other
    /// class waits for the user (spec 2.4-R2).
    pub fn is_passing(self) -> bool {
        matches!(self, Self::NetworkOrDns | Self::Timeout | Self::ProxyOrJump)
    }

    /// A runtime that needs an update is reported on the runtime axis of an
    /// established connection, not as a connection failure (spec 4.3).
    pub fn is_runtime(self) -> bool {
        matches!(self, Self::RuntimeNeedsUpdate)
    }

    /// What the user is offered for this class.
    pub fn action(self) -> FixAction {
        match self {
            Self::NetworkOrDns | Self::Timeout => FixAction::Reconnect,
            Self::ProxyOrJump => FixAction::EditJumpHosts,
            Self::Authentication => FixAction::ReviewSignIn,
            Self::HostKey => FixAction::ReviewHostKey,
            Self::MissingPermission => FixAction::ReviewPermission,
            Self::RuntimeNeedsUpdate => FixAction::OpenUpdates,
            Self::UnsupportedPlatform => FixAction::ShowRequirements,
        }
    }
}

/// The one action a failure offers. A changed host key opens the key review,
/// never a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixAction {
    Reconnect,
    EditJumpHosts,
    ReviewSignIn,
    ReviewHostKey,
    ReviewPermission,
    OpenUpdates,
    ShowRequirements,
}

/// The connection axis (spec 2.4-R1). Times are Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Connected,
    Reconnecting {
        attempt: u32,
        next_try_ms: u64,
        reason: ErrorClass,
    },
    NeedsAttention {
        reason: ErrorClass,
    },
    Unreachable {
        since_ms: u64,
        reason: ErrorClass,
    },
    /// Only Disable host sets it and only Enable host clears it.
    Disabled,
}

impl Connection {
    /// The state a failure leads to. A passing fault retries; anything else
    /// stops and waits for the user.
    pub fn failed(reason: ErrorClass, attempt: u32, next_try_ms: Option<u64>, now_ms: u64) -> Self {
        match (reason.is_passing(), next_try_ms) {
            (true, Some(next_try_ms)) => Self::Reconnecting {
                attempt,
                next_try_ms,
                reason,
            },
            (true, None) => Self::Unreachable {
                since_ms: now_ms,
                reason,
            },
            (false, _) => Self::NeedsAttention { reason },
        }
    }

    pub fn is_connected(self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// The runtime axis (spec 2.4-R1). `Unchecked` until the host inventory
/// (M4-03) reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runtime {
    Unchecked,
    /// The version, when the runtime reports one.
    Running {
        version: Option<String>,
    },
    /// Installed, with no server: a session starts one.
    NotRunning,
    /// No runtime on the host: tmux is not installed, or not on the login
    /// shell's PATH, and Herdr does not run. A tmux tab cannot open there.
    NotInstalled,
    /// `runtime` (tmux or Herdr) is outside the range Tauminus drives: a
    /// tmux before 3.2 attaches its sessions, yet makes no new one.
    NeedsUpdate {
        runtime: RuntimeKind,
        version: Option<String>,
    },
    CheckFailed {
        reason: String,
    },
}

impl Runtime {
    /// The issue that blocks a terminal on a Connected host, shown beside the
    /// connection state (spec 2.4-R3).
    pub fn blocks_terminal(&self) -> bool {
        matches!(
            self,
            Self::NotInstalled | Self::NeedsUpdate { .. } | Self::CheckFailed { .. }
        )
    }
}

/// The freshness axis (spec 2.4-R1, 4.6-R6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Live,
    Cached {
        at_ms: u64,
    },
    /// No full state of the host was read yet: nothing shown is live.
    NeverRead,
}

/// Yes, No or Unknown (spec 4.6-R12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Known {
    Yes,
    No,
    #[default]
    Unknown,
}

/// Whether a session survives the user logging out of the host and a reboot.
/// Read from the runtime; Unknown until the inventory fills it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Survival {
    pub logout: Known,
    pub reboot: Known,
}

/// A process as the host last proved it (spec 2.5-R1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Process {
    Live,
    Exited(ExitCause),
    /// The host that holds it cannot be asked.
    Unverifiable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCause {
    ClosedByUser,
    ExitedByItself,
    Signal(i32),
}

impl Process {
    /// What a lost link does to a process: a live one becomes Unverifiable,
    /// an exit the host already proved stays (spec 2.5-R7).
    #[must_use]
    pub fn link_lost(self) -> Self {
        match self {
            Self::Live => Self::Unverifiable,
            other => other,
        }
    }
}

/// One host's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostStatus {
    pub connection: Connection,
    pub runtime: Runtime,
    pub freshness: Freshness,
    pub survival: Survival,
}

impl HostStatus {
    pub fn connecting() -> Self {
        Self {
            connection: Connection::Connecting,
            runtime: Runtime::Unchecked,
            freshness: Freshness::NeverRead,
            survival: Survival::default(),
        }
    }

    /// Sets the connection axis. Leaving Connected makes a live host Cached
    /// at `now_ms`; the runtime axis keeps its last value.
    pub fn set_connection(&mut self, connection: Connection, now_ms: u64) {
        if !connection.is_connected() && self.freshness == Freshness::Live {
            self.freshness = Freshness::Cached { at_ms: now_ms };
        }
        self.connection = connection;
    }

    /// Sets the runtime axis. Connection and freshness stay.
    pub fn set_runtime(&mut self, runtime: Runtime) {
        self.runtime = runtime;
    }

    /// A fresh full state arrived over a Connected link: the host is Live
    /// again. Ignored while not connected, so cached data never reads Live.
    pub fn refreshed(&mut self) -> bool {
        if self.connection.is_connected() {
            self.freshness = Freshness::Live;
            true
        } else {
            false
        }
    }
}

/// Input to a pane that shows a host's screen (spec 4.6-R7): locked from the
/// moment the link is lost until the link is back and a fresh screen arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneInput {
    Open,
    Locked { cached_at_ms: u64 },
}

impl PaneInput {
    #[must_use]
    pub fn link_lost(self, now_ms: u64) -> Self {
        match self {
            Self::Open => Self::Locked {
                cached_at_ms: now_ms,
            },
            Self::Locked { .. } => self,
        }
    }

    /// A screen arrived. It unlocks input only when it came over a Connected
    /// link after the loss.
    #[must_use]
    pub fn screen(self, connection: Connection) -> Self {
        if connection.is_connected() {
            Self::Open
        } else {
            self
        }
    }

    pub fn accepts_input(self) -> bool {
        matches!(self, Self::Open)
    }
}

/// Counts for the status bar: hosts offline and hosts reconnecting
/// (spec 2.4, 4.6). Disabled is the user's choice and counts as neither.
pub fn offline_and_reconnecting<'a>(
    connections: impl IntoIterator<Item = &'a Connection>,
) -> (usize, usize) {
    connections
        .into_iter()
        .fold((0, 0), |(off, re), c| match c {
            Connection::NeedsAttention { .. } | Connection::Unreachable { .. } => (off + 1, re),
            Connection::Reconnecting { .. } => (off, re + 1),
            _ => (off, re),
        })
}

#[cfg(test)]
mod tests;

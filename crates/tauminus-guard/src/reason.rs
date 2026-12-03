// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fixed deny reasons of ADR 0045, "Every failure the helper can see
//! denies". The check prints only these: a code and a fixed sentence, never
//! the command, its working directory or a pattern (G4).

use tauminus_domain::DenyReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Reason {
    // Made by the check itself.
    BadInput,
    TooLong,
    NoAgent,
    BadSession,
    FolderUnsafe,
    NoBroker,
    BrokerGone,
    WrongSocketOwner,
    WrongBroker,
    ConnectTimeout,
    NoVerdict,
    // Given by the broker.
    BrokerFull,
    BadRequest,
    ProtocolMismatch,
    UnknownAgent,
    PolicyUnavailable,
    CheckTimeout,
    CheckFailed,
    TooManyHeld,
    AgentBusy,
    Incomplete,
    PolicyChanged,
    NoAnswer,
    DeniedByUser,
    AgentEnded,
    /// The check's connection closed while its call was open. Only in
    /// `cancelled` and `call` frames: nobody is left to print it.
    ClientGone,
}

/// Every reason, for lookups and tests.
pub(crate) const ALL: &[Reason] = &[
    Reason::BadInput,
    Reason::TooLong,
    Reason::NoAgent,
    Reason::BadSession,
    Reason::FolderUnsafe,
    Reason::NoBroker,
    Reason::BrokerGone,
    Reason::WrongSocketOwner,
    Reason::WrongBroker,
    Reason::ConnectTimeout,
    Reason::NoVerdict,
    Reason::BrokerFull,
    Reason::BadRequest,
    Reason::ProtocolMismatch,
    Reason::UnknownAgent,
    Reason::PolicyUnavailable,
    Reason::CheckTimeout,
    Reason::CheckFailed,
    Reason::TooManyHeld,
    Reason::AgentBusy,
    Reason::Incomplete,
    Reason::PolicyChanged,
    Reason::NoAnswer,
    Reason::DeniedByUser,
    Reason::AgentEnded,
    Reason::ClientGone,
];

impl Reason {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::BadInput => "bad-input",
            Self::TooLong => "too-long",
            Self::NoAgent => "no-agent",
            Self::BadSession => "bad-session",
            Self::FolderUnsafe => "folder-unsafe",
            Self::NoBroker => "no-broker",
            Self::BrokerGone => "broker-gone",
            Self::WrongSocketOwner => "wrong-socket-owner",
            Self::WrongBroker => "wrong-broker",
            Self::ConnectTimeout => "connect-timeout",
            Self::NoVerdict => "no-verdict",
            Self::BrokerFull => "broker-full",
            Self::BadRequest => "bad-request",
            Self::ProtocolMismatch => "protocol-mismatch",
            Self::UnknownAgent => "unknown-agent",
            Self::PolicyUnavailable => "policy-unavailable",
            Self::CheckTimeout => "check-timeout",
            Self::CheckFailed => "check-failed",
            Self::TooManyHeld => "too-many-held",
            Self::AgentBusy => "agent-busy",
            Self::Incomplete => "incomplete",
            Self::PolicyChanged => "policy-changed",
            Self::NoAnswer => "no-answer",
            Self::DeniedByUser => "denied-by-user",
            Self::AgentEnded => "agent-ended",
            Self::ClientGone => "client-gone",
        }
    }

    /// The sentence the agent prints after the code.
    pub(crate) fn sentence(self) -> &'static str {
        match self {
            Self::BadInput => "the hook input is not a shell call the guard can read",
            Self::TooLong => "the command or its working directory is longer than the guard reads",
            Self::NoAgent => "TAUMINUS_AGENT is unset or not an agent key",
            Self::BadSession => "TAUMINUS_SESSION is not a session token",
            Self::FolderUnsafe => {
                "the guard folder is a link, not this user's, or open to other users"
            }
            Self::NoBroker => {
                "policy unavailable: the Tauminus desktop is not connected to this host"
            }
            Self::BrokerGone => "policy unavailable: the guard broker stopped",
            Self::WrongSocketOwner => {
                "the guard socket is not a socket of this user with mode 0600"
            }
            Self::WrongBroker => "the process behind the guard socket runs as another user",
            Self::ConnectTimeout => "the guard broker did not take the call within 2 s",
            Self::NoVerdict => "the guard broker gave no verdict",
            Self::BrokerFull => "the guard broker has too many open calls",
            Self::BadRequest => "the guard broker could not read the call",
            Self::ProtocolMismatch => "the guard helper and its broker speak different protocols",
            Self::UnknownAgent => "this agent is not registered with the guard",
            Self::PolicyUnavailable => {
                "policy unavailable: the guard has no policy for this host yet"
            }
            Self::CheckTimeout => "the guard did not finish the check within 3 s",
            Self::CheckFailed => "the guard check failed",
            Self::TooManyHeld => "16 calls already wait for the user",
            Self::AgentBusy => "this agent already has 4 calls in the check",
            Self::Incomplete => {
                "the command ends inside a quote, a here-document or a continued line"
            }
            Self::PolicyChanged => "policy changed, ask again",
            Self::NoAnswer => "no answer in 5 minutes",
            Self::DeniedByUser => "the user denied this command",
            Self::AgentEnded => "the agent ended",
            Self::ClientGone => "the call ended before its verdict",
        }
    }

    /// The reason a verdict names. `None` for a code no broker sends.
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        ALL.iter().copied().find(|reason| reason.id() == id)
    }

    /// Reasons a broker may put in a verdict.
    pub(crate) fn broker_sends(self) -> bool {
        matches!(
            self,
            Self::BrokerFull
                | Self::BadRequest
                | Self::ProtocolMismatch
                | Self::UnknownAgent
                | Self::PolicyUnavailable
                | Self::CheckTimeout
                | Self::CheckFailed
                | Self::TooManyHeld
                | Self::AgentBusy
                | Self::Incomplete
                | Self::PolicyChanged
                | Self::NoAnswer
                | Self::DeniedByUser
                | Self::AgentEnded
        )
    }
}

impl From<DenyReason> for Reason {
    fn from(reason: DenyReason) -> Self {
        match reason {
            DenyReason::CheckFailed => Self::CheckFailed,
            DenyReason::CheckTimeout => Self::CheckTimeout,
            DenyReason::PolicyUnavailable => Self::PolicyUnavailable,
            DenyReason::PolicyChanged => Self::PolicyChanged,
            DenyReason::Incomplete => Self::Incomplete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_round_trip() {
        for reason in ALL {
            assert_eq!(Reason::from_id(reason.id()), Some(*reason));
            assert_eq!(ALL.iter().filter(|r| r.id() == reason.id()).count(), 1);
        }
        assert_eq!(Reason::from_id("nope"), None);
    }

    #[test]
    fn domain_reasons_keep_their_ids() {
        for reason in [
            DenyReason::CheckFailed,
            DenyReason::CheckTimeout,
            DenyReason::PolicyUnavailable,
            DenyReason::PolicyChanged,
            DenyReason::Incomplete,
        ] {
            assert_eq!(Reason::from(reason).id(), reason.id());
        }
    }

    #[test]
    fn no_broker_says_policy_unavailable() {
        assert!(Reason::NoBroker.sentence().contains("policy unavailable"));
    }
}

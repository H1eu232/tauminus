// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;

use super::*;

#[test]
fn axes_change_independently() {
    let mut s = HostStatus::connecting();
    assert_eq!(s.freshness, Freshness::NeverRead);
    s.set_connection(Connection::Connected, 1_000);
    // Connected is not live before the host's state was read.
    assert_eq!(s.freshness, Freshness::NeverRead);
    assert!(s.refreshed());
    s.set_runtime(Runtime::Running {
        version: Some("3.6a".into()),
    });
    assert_eq!(s.freshness, Freshness::Live);

    // Runtime changes alone.
    s.set_runtime(Runtime::NeedsUpdate {
        runtime: RuntimeKind::Tmux,
        version: Some("2.9".into()),
    });
    assert_eq!(s.connection, Connection::Connected);
    assert_eq!(s.freshness, Freshness::Live);

    // Connection changes alone: runtime keeps its last value, freshness
    // becomes Cached at the time of the loss.
    let lost = Connection::failed(ErrorClass::Timeout, 1, Some(1_500), 1_000);
    s.set_connection(lost, 1_000);
    assert_eq!(
        s.runtime,
        Runtime::NeedsUpdate {
            runtime: RuntimeKind::Tmux,
            version: Some("2.9".into())
        }
    );
    assert_eq!(s.freshness, Freshness::Cached { at_ms: 1_000 });

    // A second change while cached keeps the first time.
    s.set_connection(Connection::Connecting, 2_000);
    assert_eq!(s.freshness, Freshness::Cached { at_ms: 1_000 });
}

#[test]
fn connected_does_not_read_live_until_refreshed() {
    let mut s = HostStatus::connecting();
    s.set_connection(
        Connection::Unreachable {
            since_ms: 5,
            reason: ErrorClass::NetworkOrDns,
        },
        5,
    );
    assert!(!s.refreshed());
    // Never read: losing a link it never had does not invent a cached time.
    assert_eq!(s.freshness, Freshness::NeverRead);
    s.set_connection(Connection::Connected, 10);
    assert!(s.refreshed());
    assert_eq!(s.freshness, Freshness::Live);
    s.set_connection(
        Connection::Unreachable {
            since_ms: 20,
            reason: ErrorClass::Timeout,
        },
        20,
    );
    assert_eq!(s.freshness, Freshness::Cached { at_ms: 20 });
    s.set_connection(Connection::Connected, 30);
    assert_eq!(s.freshness, Freshness::Cached { at_ms: 20 });
}

#[test]
fn each_class_has_its_own_action_and_kind() {
    let actions: HashSet<_> = ErrorClass::ALL.iter().map(|c| c.action()).collect();
    // Network and timeout share Reconnect; every other class has its own.
    assert_eq!(actions.len(), 7);
    assert_eq!(ErrorClass::HostKey.action(), FixAction::ReviewHostKey);

    let passing: Vec<_> = ErrorClass::ALL
        .into_iter()
        .filter(|c| c.is_passing())
        .collect();
    assert_eq!(
        passing,
        [
            ErrorClass::NetworkOrDns,
            ErrorClass::Timeout,
            ErrorClass::ProxyOrJump
        ]
    );
    for class in [
        ErrorClass::Authentication,
        ErrorClass::HostKey,
        ErrorClass::MissingPermission,
        ErrorClass::UnsupportedPlatform,
    ] {
        assert_eq!(
            Connection::failed(class, 3, Some(9), 1),
            Connection::NeedsAttention { reason: class }
        );
    }
    assert_eq!(
        Connection::failed(ErrorClass::ProxyOrJump, 2, Some(9), 1),
        Connection::Reconnecting {
            attempt: 2,
            next_try_ms: 9,
            reason: ErrorClass::ProxyOrJump
        }
    );
    assert_eq!(
        Connection::failed(ErrorClass::Timeout, 2, None, 7),
        Connection::Unreachable {
            since_ms: 7,
            reason: ErrorClass::Timeout
        }
    );
    assert!(ErrorClass::RuntimeNeedsUpdate.is_runtime());
}

#[test]
fn connected_host_with_runtime_issue_stays_connected() {
    let mut s = HostStatus::connecting();
    s.set_connection(Connection::Connected, 1);
    s.set_runtime(Runtime::CheckFailed {
        reason: "tmux: not found".into(),
    });
    assert_eq!(s.connection, Connection::Connected);
    assert!(s.runtime.blocks_terminal());
    assert!(
        !Runtime::Running {
            version: Some("3.6a".into())
        }
        .blocks_terminal()
    );
}

#[test]
fn a_missing_runtime_blocks_a_terminal_and_a_stopped_server_does_not() {
    assert!(Runtime::NotInstalled.blocks_terminal());
    assert!(!Runtime::NotRunning.blocks_terminal());
}

#[test]
fn lost_link_never_exits_a_process() {
    assert_eq!(Process::Live.link_lost(), Process::Unverifiable);
    assert_eq!(
        Process::Exited(ExitCause::Signal(9)).link_lost(),
        Process::Exited(ExitCause::Signal(9))
    );
    assert_eq!(Process::Unverifiable.link_lost(), Process::Unverifiable);
}

#[test]
fn pane_input_unlocks_only_after_fresh_screen_on_connected_link() {
    let input = PaneInput::Open.link_lost(42);
    assert_eq!(input, PaneInput::Locked { cached_at_ms: 42 });
    assert!(!input.accepts_input());
    // A screen over a link that is still down keeps the lock and its time.
    let reconnecting = Connection::Reconnecting {
        attempt: 1,
        next_try_ms: 50,
        reason: ErrorClass::NetworkOrDns,
    };
    assert_eq!(input.screen(reconnecting), input);
    // A second loss keeps the first time.
    assert_eq!(input.link_lost(99), input);
    assert!(input.screen(Connection::Connected).accepts_input());
}

#[test]
fn status_bar_counts_offline_and_reconnecting() {
    let all = [
        Connection::Connected,
        Connection::Disabled,
        Connection::Connecting,
        Connection::NeedsAttention {
            reason: ErrorClass::HostKey,
        },
        Connection::Unreachable {
            since_ms: 1,
            reason: ErrorClass::NetworkOrDns,
        },
        Connection::Reconnecting {
            attempt: 1,
            next_try_ms: 2,
            reason: ErrorClass::Timeout,
        },
        Connection::Reconnecting {
            attempt: 4,
            next_try_ms: 2,
            reason: ErrorClass::ProxyOrJump,
        },
    ];
    assert_eq!(offline_and_reconnecting(&all), (2, 2));
}

#[test]
fn survival_is_unknown_by_default() {
    let s = HostStatus::connecting();
    assert_eq!(
        s.survival,
        Survival {
            logout: Known::Unknown,
            reboot: Known::Unknown
        }
    );
    assert_eq!(s.runtime, Runtime::Unchecked);
}

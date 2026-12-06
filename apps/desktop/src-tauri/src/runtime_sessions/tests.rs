// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_app::{Change, TmuxError};

use super::*;

#[test]
fn a_witness_is_a_whole_number_of_seconds_below_two_to_the_53() {
    let largest = 9_007_199_254_740_991.0_f64;
    for ok in [0.0, -0.0, 1.0, 1_700_000_005.0, largest] {
        let witness = witness_of(ok).unwrap_or_else(|e| panic!("{ok}: {}", e.message));
        // What reaches the view reads back to the same number.
        assert!(
            (witness_f64(witness) - ok.abs()).abs() < f64::EPSILON,
            "{ok}"
        );
    }
    for bad in [
        -1.0,
        1.5,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        largest + 2.0,
        1e300,
        f64::MIN_POSITIVE,
    ] {
        assert_eq!(
            witness_of(bad).unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
}

#[test]
fn every_stored_witness_survives_the_view_and_back() {
    // The domain bounds what is stored, and the view number is exact there.
    for witness in [0_u64, 1, 1_700_000_005, (1 << 53) - 2, (1 << 53) - 1] {
        assert_eq!(witness_of(witness_f64(witness)).unwrap(), witness);
    }
    // A stored value past the bound cannot be shown wrongly: it is clamped,
    // and the domain refused it before it was stored.
    assert_eq!(witness_of(witness_f64(u64::MAX)).unwrap(), (1 << 53) - 1);
}

fn view(instance: &str, runtime_id: &str) -> SessionKeyView {
    SessionKeyView {
        instance: instance.to_owned(),
        runtime_id: runtime_id.to_owned(),
    }
}

#[test]
fn the_key_of_a_view_is_checked_in_all_three_parts_and_only_for_tmux() {
    let host = HostId::parse("web").unwrap();
    let key = key_of(&host, &view("tmux:4242:1700000000", "$3")).unwrap();
    assert_eq!(key.host, HostRef::Saved(host.clone()));
    assert_eq!(view_of(&key).instance, "tmux:4242:1700000000");
    for (instance, id) in [
        ("herdr:core1", "t7"),
        ("tmux:4242", "$3"),
        ("tmux:4242:1700000000", ""),
        ("tmux:4242:1700000000", "a b"),
        ("", "$3"),
    ] {
        assert_eq!(
            key_of(&host, &view(instance, id)).unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{instance} {id}"
        );
    }
}

#[test]
fn each_failure_has_the_code_the_view_acts_on() {
    use tauminus_app::ports::ConnectError;
    let cases: Vec<(TmuxError, ErrorCode)> = vec![
        (TmuxError::WrongHost, ErrorCode::InvalidArgument),
        (TmuxError::AlreadyOpen, ErrorCode::AlreadyExists),
        (TmuxError::NameTaken("x".into()), ErrorCode::AlreadyExists),
        (
            TmuxError::Changed(Change::InstanceChanged),
            ErrorCode::SessionChanged,
        ),
        (
            TmuxError::Changed(Change::WitnessChanged),
            ErrorCode::SessionChanged,
        ),
        (
            TmuxError::Changed(Change::Mismatch),
            ErrorCode::SessionChanged,
        ),
        (TmuxError::Changed(Change::Gone), ErrorCode::SessionGone),
        (
            TmuxError::Changed(Change::NotRunning),
            ErrorCode::SessionGone,
        ),
        (TmuxError::CheckFailed("x".into()), ErrorCode::CheckFailed),
        (TmuxError::Unconfirmed, ErrorCode::Unconfirmed),
        (TmuxError::NotInstalled, ErrorCode::RuntimeMissing),
        (TmuxError::TooOld("3.1".into()), ErrorCode::Unsupported),
        (TmuxError::Refused("x".into()), ErrorCode::ProtocolError),
        (TmuxError::Ended, ErrorCode::NotFound),
        (TmuxError::NoSuchPane, ErrorCode::NotFound),
        (
            TmuxError::AttachUnavailable("x".into()),
            ErrorCode::NotFound,
        ),
        (
            TmuxError::Connect(ConnectError::Cancelled),
            ErrorCode::Cancelled,
        ),
    ];
    for (error, code) in cases {
        let text = format!("{error:?}");
        assert_eq!(CommandError::from(error).code, code, "{text}");
    }
}

#[test]
fn a_changed_or_gone_session_names_what_happened_in_plain_words() {
    for (change, words) in [
        (Change::InstanceChanged, "restarted"),
        (Change::Gone, "ended"),
        (Change::NotRunning, "not running"),
        (Change::Mismatch, "Nothing was done"),
    ] {
        let error = CommandError::from(TmuxError::Changed(change));
        assert!(
            error.message.contains(words),
            "{change:?}: {}",
            error.message
        );
    }
}

#[test]
fn a_failure_after_a_create_keeps_the_identity_for_the_view() {
    use tauminus_app::ports::ConnectError;
    let host = HostId::parse("web").unwrap();
    let key = key_of(&host, &view("tmux:4242:1700000000", "$3")).unwrap();
    let error = TmuxError::Created {
        key,
        witness: 1_700_000_005,
        cause: Box::new(TmuxError::Connect(ConnectError::Cancelled)),
    };
    let created = created_of(&error).expect("the created identity");
    assert_eq!(created.key.instance, "tmux:4242:1700000000");
    assert_eq!(created.key.runtime_id, "$3");
    assert!((created.witness - 1_700_000_005.0).abs() < f64::EPSILON);
    // The cause keeps its own code for the view.
    assert_eq!(CommandError::from(error).code, ErrorCode::Cancelled);
    // Every other error carries none.
    assert!(created_of(&TmuxError::Unconfirmed).is_none());
    assert!(created_of(&TmuxError::NameTaken("x".into())).is_none());
}

#[test]
fn what_the_host_proved_after_a_failed_attach_picks_the_code_and_so_the_action() {
    use tauminus_app::ports::ConnectError;
    // Evidence: New session is offered for these codes.
    for (error, code) in [
        (
            TmuxError::Changed(Change::NotRunning),
            ErrorCode::SessionGone,
        ),
        (TmuxError::Changed(Change::Gone), ErrorCode::SessionGone),
        (
            TmuxError::Changed(Change::InstanceChanged),
            ErrorCode::SessionChanged,
        ),
        (
            TmuxError::Changed(Change::WitnessChanged),
            ErrorCode::SessionChanged,
        ),
    ] {
        let text = format!("{error:?}");
        assert_eq!(CommandError::from(error).code, code, "{text}");
    }
    // Nothing proved: Try again only. A diagnostic, an ended client and a
    // dropped link all stay ambiguous.
    for error in [
        TmuxError::AttachUnavailable("tmux did not attach the session.".into()),
        TmuxError::Ended,
        TmuxError::CheckFailed("The host could not be reached.".into()),
        TmuxError::Connect(ConnectError::Cancelled),
    ] {
        let text = format!("{error:?}");
        let code = CommandError::from(error).code;
        assert!(
            !matches!(code, ErrorCode::SessionGone | ErrorCode::SessionChanged),
            "{text} became {code:?}"
        );
    }
}

#[test]
fn a_failed_create_keeps_the_class_of_its_connect_failure() {
    use tauminus_app::ports::ConnectError;
    let progress = tauminus_app::CreateProgress::default();
    for (error, class) in [
        (
            ConnectError::Timeout {
                host: "web".into(),
                port: 22,
                seconds: 15,
            },
            ErrorClassView::Timeout,
        ),
        (
            ConnectError::Proxy("bastion refused the forward".into()),
            ErrorClassView::ProxyOrJump,
        ),
    ] {
        let failure = create_failure(
            CommandError::from(TmuxError::Connect(error)),
            None,
            &progress,
        );
        assert_eq!(failure.code, ErrorCode::ConnectFailed);
        assert_eq!(failure.class, Some(class));
        let json = serde_json::to_value(&failure).unwrap();
        assert!(json["class"].is_string(), "{json}");
    }
}

#[test]
fn an_old_tmux_core_needs_a_runtime_update_not_another_platform() {
    for error in [
        TmuxError::TooOld("3.1".into()),
        TmuxError::Version("3.0a".into()),
    ] {
        let failure = CommandError::from(error);
        assert_eq!(failure.code, ErrorCode::Unsupported);
        assert_eq!(failure.class, Some(ErrorClassView::RuntimeNeedsUpdate));
    }
    // Not installed is no update: it keeps no class.
    assert_eq!(CommandError::from(TmuxError::NotInstalled).class, None);
}

#[test]
fn a_missing_tmux_is_a_runtime_to_install_not_an_unsupported_platform() {
    let failure = CommandError::from(TmuxError::NotInstalled);
    assert_eq!(failure.code, ErrorCode::RuntimeMissing);
    assert_eq!(failure.class, None);
    // A tmux that ran and whose client then ended is no missing one.
    assert_eq!(
        CommandError::from(TmuxError::NotStarted).code,
        ErrorCode::RuntimeFailed
    );
    // A split window is something tabs cannot show, on any platform.
    assert_eq!(
        CommandError::from(TmuxError::Split).code,
        ErrorCode::Unsupported
    );
}

#[test]
fn a_creation_token_is_32_lowercase_hex_digits() {
    let good = "0123456789abcdef0123456789abcdef";
    assert_eq!(creation_token(good).unwrap(), good);
    for bad in [
        "",
        "abc",
        &good.to_uppercase(),
        &format!("{good}0"),
        "g123456789abcdef0123456789abcdef",
        "é123456789abcdef0123456789abcde",
    ] {
        assert_eq!(
            creation_token(bad).unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{bad:?}"
        );
    }
}

#[test]
fn an_attach_takes_a_tmux_key_or_a_herdr_terminal_address() {
    let host = HostId::parse("web").unwrap();
    let tmux = attach_key_of(&host, &view("tmux:4242:1700000000", "$3")).unwrap();
    assert_eq!(tmux.instance.kind(), tauminus_domain::RuntimeKind::Tmux);
    let herdr = attach_key_of(&host, &view("herdr:core1", "t7")).unwrap();
    assert_eq!(herdr.instance.kind(), tauminus_domain::RuntimeKind::Herdr);
    assert_eq!(view_of(&herdr).runtime_id, "t7");
    // Herdr's 20th terminal and on carry consonants (herdr-core `terminals.rs`).
    for address in ["t1b", "t65jk"] {
        let herdr = attach_key_of(&host, &view("herdr:core1", address)).unwrap();
        assert_eq!(view_of(&herdr).runtime_id, address);
    }
    for (instance, id) in [
        ("herdr:core1", "$3"),
        ("herdr:core1", "t0"),
        ("herdr:core1", "t1a"),
        ("herdr:core1", "t1l"),
        ("herdr:core1", "t1B"),
        ("herdr:core1", "t"),
        ("herdr:core1", "t7 x"),
        ("herdr:", "t7"),
        ("tmux:4242:1700000000", "t7"),
    ] {
        assert_eq!(
            attach_key_of(&host, &view(instance, id)).unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{instance} {id}"
        );
    }
    // Rename and End stay tmux-only.
    assert!(key_of(&host, &view("herdr:core1", "t7")).is_err());
}

#[test]
fn each_herdr_failure_has_the_code_the_view_acts_on_and_says_what_happened() {
    let cases: Vec<(HerdrError, ErrorCode, &str)> = vec![
        (HerdrError::AlreadyOpen, ErrorCode::AlreadyExists, "open"),
        (
            HerdrError::NotInstalled,
            ErrorCode::Unsupported,
            "not installed",
        ),
        (
            HerdrError::NeedsUpdate("0.1.20".into()),
            ErrorCode::Unsupported,
            "0.1.20 needs an update",
        ),
        (
            HerdrError::CheckFailed("The host did not answer within 15 s.".into()),
            ErrorCode::CheckFailed,
            "did not answer",
        ),
        (
            HerdrError::AttachFailed {
                step: 2,
                cause: "no terminal t7".into(),
            },
            ErrorCode::CheckFailed,
            "Attach failed at step 2: no terminal t7",
        ),
        (
            HerdrError::Changed(HerdrChange::Reset),
            ErrorCode::SessionChanged,
            "reset",
        ),
        (
            HerdrError::Changed(HerdrChange::WitnessChanged),
            ErrorCode::SessionChanged,
            "Another Herdr terminal",
        ),
        (
            HerdrError::Changed(HerdrChange::Gone),
            ErrorCode::SessionGone,
            "ended",
        ),
        (
            HerdrError::Changed(HerdrChange::Finished),
            ErrorCode::SessionGone,
            "finished",
        ),
        (
            HerdrError::Restarted,
            ErrorCode::SessionChanged,
            "restarted while attaching. Nothing is attached",
        ),
        (
            HerdrError::Reset,
            ErrorCode::SessionChanged,
            "reset while attaching",
        ),
    ];
    for (error, code, words) in cases {
        let text = format!("{error:?}");
        let error = CommandError::from(error);
        assert_eq!(error.code, code, "{text}");
        assert!(error.message.contains(words), "{text}: {}", error.message);
    }
}

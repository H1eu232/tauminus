// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn paths_from_the_view_are_bounded() {
    assert!(checked("/srv").is_ok());
    assert!(checked("").is_err());
    assert!(checked("a\0b").is_err());
    assert!(checked(&"a".repeat(MAX_PATH + 1)).is_err());
}

#[test]
fn a_local_listing_shows_links_as_links_and_names_its_parent() {
    let dir = std::env::temp_dir().join(format!("tauminus-local-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("file"), b"abc").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("file", dir.join("link")).unwrap();
    let listing = read_local(&dir).unwrap();
    let mut kinds: Vec<_> = listing
        .entries
        .iter()
        .map(|e| (e.name.clone(), e.kind, e.size))
        .collect();
    kinds.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(kinds[0], ("file".into(), EntryKindSpec::File, 3.0));
    #[cfg(unix)]
    assert_eq!(kinds[1].1, EntryKindSpec::Link);
    assert!(
        kinds
            .iter()
            .any(|k| k.0 == "sub" && k.1 == EntryKindSpec::Dir)
    );
    assert!(listing.parent.is_some());
    assert!(read_local(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_errors_map_to_stable_codes() {
    let code = |error: FilesError| CommandError::from(error).code;
    assert!(matches!(code(FilesError::NoSession), ErrorCode::NotFound));
    assert!(matches!(
        code(FilesError::TooManySessions),
        ErrorCode::LimitReached
    ));
    assert!(matches!(
        code(FilesError::Sftp(SftpError::Cancelled)),
        ErrorCode::Cancelled
    ));
    assert!(matches!(
        code(FilesError::Connect(
            tauminus_app::ports::ConnectError::AuthFailed {
                endpoint: "a@b".into(),
                tried: vec![],
            }
        )),
        ErrorCode::AuthFailed
    ));
    assert!(matches!(
        code(FilesError::Connect(
            tauminus_app::ports::ConnectError::Secret(tauminus_app::vault::SecretError {
                manager: "1Password",
                message: "not signed in".into(),
                sign_in: "run op signin",
            })
        )),
        ErrorCode::SecretUnavailable
    ));
}

fn state(status: TransferStatus) -> TransferState {
    TransferState {
        id: 7,
        session: 2,
        direction: Direction::Upload,
        name: "a.log".into(),
        source: "/home/me/a.log".into(),
        destination: "/srv/a.log".into(),
        progress: tauminus_app::ports::TransferProgress {
            done: 5,
            total: 10,
            resumed_from: 2,
        },
        status,
        cause: None,
        note: None,
        stopping: false,
        resume: None,
        speed: None,
        seconds_left: None,
        leftover: None,
        cleaning: false,
        revision: 7,
    }
}

#[test]
fn every_state_reaches_the_view_with_its_name() {
    let kind = |status| {
        serde_json::to_value(TransferView::from(state(status))).unwrap()["status"]["kind"].clone()
    };
    assert_eq!(kind(TransferStatus::Queued), "queued");
    assert_eq!(kind(TransferStatus::Transferring), "transferring");
    assert_eq!(kind(TransferStatus::Paused), "paused");
    assert_eq!(kind(TransferStatus::Completed), "completed");
    assert_eq!(kind(TransferStatus::Failed), "failed");
    assert_eq!(kind(TransferStatus::Cancelled), "cancelled");
}

#[test]
fn a_failed_row_carries_its_cause_and_the_resume_note() {
    let mut failed = state(TransferStatus::Failed);
    failed.cause = Some("no space left".into());
    failed.resume = Some(Start::Resume { offset: 4096 });
    let view = serde_json::to_value(TransferView::from(failed)).unwrap();
    assert_eq!(view["status"]["reason"], "no space left");
    assert_eq!(view["resume"]["kind"], "from");
    assert_eq!(view["resume"]["offset"], 4096.0);
    assert_eq!(view["source"], "/home/me/a.log");
    assert_eq!(view["destination"], "/srv/a.log");
    let mut paused = state(TransferStatus::Paused);
    paused.resume = Some(Start::Fresh);
    let view = serde_json::to_value(TransferView::from(paused)).unwrap();
    assert_eq!(view["resume"]["kind"], "again");
}

#[test]
fn speed_and_time_left_are_missing_until_the_queue_has_them() {
    let view =
        serde_json::to_value(TransferView::from(state(TransferStatus::Transferring))).unwrap();
    assert!(view["speed"].is_null() && view["secondsLeft"].is_null());
    let mut known = state(TransferStatus::Transferring);
    known.speed = Some(2048);
    known.seconds_left = Some(30);
    let view = serde_json::to_value(TransferView::from(known)).unwrap();
    assert_eq!(view["speed"], 2048.0);
    assert_eq!(view["secondsLeft"], 30.0);
}

#[test]
fn queue_errors_map_to_stable_codes() {
    let code = |error: FilesError| CommandError::from(error).code;
    assert!(matches!(code(FilesError::NoTransfer), ErrorCode::NotFound));
    assert!(matches!(
        code(FilesError::TooManyTransfers),
        ErrorCode::LimitReached
    ));
    let illegal = FilesError::Transition(tauminus_domain::TransferTransitionError::Illegal {
        from: TransferStatus::Completed,
        action: "pause",
    });
    assert!(matches!(code(illegal), ErrorCode::NotAllowed));
}

#[test]
fn a_host_to_host_copy_reaches_the_view_as_a_copy() {
    let mut copy = state(TransferStatus::Transferring);
    copy.direction = Direction::Copy;
    let view = serde_json::to_value(TransferView::from(copy)).unwrap();
    assert_eq!(view["direction"], "copy");
}

#[test]
fn a_part_file_left_behind_reaches_the_view() {
    let mut row = state(TransferStatus::Cancelled);
    row.leftover = Some("The part file was left on the host".into());
    let view = serde_json::to_value(TransferView::from(row)).unwrap();
    assert_eq!(view["leftover"], "The part file was left on the host");
    let clean = serde_json::to_value(TransferView::from(state(TransferStatus::Cancelled))).unwrap();
    assert!(clean["leftover"].is_null());
}

#[test]
fn a_row_being_cleaned_says_so() {
    let mut row = state(TransferStatus::Cancelled);
    row.cleaning = true;
    let view = serde_json::to_value(TransferView::from(row)).unwrap();
    assert_eq!(view["cleaning"], true);
    let idle = serde_json::to_value(TransferView::from(state(TransferStatus::Cancelled))).unwrap();
    assert_eq!(idle["cleaning"], false);
}

#[test]
fn the_revision_reaches_the_view_and_an_ack_names_one() {
    let view = serde_json::to_value(TransferView::from(state(TransferStatus::Completed))).unwrap();
    assert_eq!(view["revision"], 7);
    let ack: AckSpec = serde_json::from_str(r#"{"id":3,"revision":7}"#).unwrap();
    assert_eq!((ack.id, ack.revision), (3, 7));
}

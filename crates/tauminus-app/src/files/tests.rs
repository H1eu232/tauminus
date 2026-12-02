// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tauminus_domain::{Source, TransferLimits};

use super::*;
use crate::fakes::{FakeConnector, FakeSftp, login, prompter};
use crate::ports::SshConnector;

fn files() -> (Arc<FakeConnector>, Files) {
    let connector = Arc::new(FakeConnector::default());
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    (connector, Files::new(connections))
}

fn sftp(connector: &FakeConnector) -> Arc<FakeSftp> {
    Arc::clone(&connector.made.lock().unwrap()[0].sftp)
}

async fn open(files: &Files) -> u64 {
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap()
}

fn limits(concurrent: usize) -> TransferLimits {
    TransferLimits {
        concurrent,
        ..TransferLimits::default()
    }
}

fn active(t: &TransferState) -> bool {
    matches!(
        t.status,
        TransferStatus::Queued | TransferStatus::Transferring
    )
}

async fn settle(files: &Files) -> Vec<TransferState> {
    settle_within(files, Duration::from_secs(5)).await
}

/// Waits until nothing is Queued or Transferring.
async fn settle_within(files: &Files, limit: Duration) -> Vec<TransferState> {
    tokio::time::timeout(limit, async {
        loop {
            let states = files.transfers();
            if !states.iter().any(active) {
                return states;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("transfers settle: {:?}", files.transfers()))
}

/// Waits until `ready` holds for the transfer.
async fn until(files: &Files, id: u64, ready: impl Fn(&TransferState) -> bool) -> TransferState {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(t) = files.transfers().into_iter().find(|t| t.id == id)
                && ready(&t)
            {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("transfer {id} ready: {:?}", files.transfers()))
}

/// Acknowledges every finished row listed, as a view that handled them.
fn ack_all(files: &Files) {
    let acks: Vec<(u64, u64)> = files
        .transfers()
        .iter()
        .filter(|t| t.status.is_finished())
        .map(|t| (t.id, t.revision))
        .collect();
    files.acknowledge(&acks);
}

fn get(files: &Files, id: u64) -> TransferState {
    files
        .transfers()
        .into_iter()
        .find(|t| t.id == id)
        .unwrap_or_else(|| panic!("transfer {id} listed"))
}

fn download(files: &Files, session: u64, name: &str) -> u64 {
    files
        .download(
            session,
            &format!("/srv/{name}"),
            Path::new("/tmp/into"),
            true,
        )
        .unwrap()
}

#[tokio::test]
async fn a_download_lands_under_its_checked_name_in_the_folder() {
    let (connector, files) = files();
    let id = open(&files).await;
    files
        .download(id, "/var/log/app.log", Path::new("/tmp/into"), false)
        .unwrap();
    let states = settle(&files).await;
    assert_eq!(states[0].status, TransferStatus::Completed);
    assert_eq!(states[0].name, "app.log");
    assert_eq!(states[0].source, "/var/log/app.log");
    assert_eq!(states[0].destination, "/tmp/into/app.log");
    assert_eq!(states[0].direction, Direction::Download);
    assert_eq!(states[0].progress.done, states[0].progress.total);
    let job = sftp(&connector).downloads.lock().unwrap()[0].clone();
    assert_eq!(job.local, Path::new("/tmp/into/app.log"));
    assert_eq!(job.host, "db");
}

#[tokio::test]
async fn an_upload_lists_its_source_and_destination() {
    let (_, files) = files();
    let id = open(&files).await;
    files
        .upload(id, Path::new("/tmp/f"), "/srv", true, "/tmp/state".into())
        .unwrap();
    let states = settle(&files).await;
    assert_eq!(states[0].status, TransferStatus::Completed);
    assert_eq!(states[0].source, "/tmp/f");
    assert_eq!(states[0].destination, "/srv/f");
    assert_eq!(states[0].direction, Direction::Upload);
}

#[tokio::test]
async fn names_that_would_leave_the_folder_are_refused_before_anything_runs() {
    let (connector, files) = files();
    let id = open(&files).await;
    for remote in ["/srv/..", "/srv/.", "/srv/a\nb", "/srv/\u{202E}txt.exe"] {
        let result = files.download(id, remote, Path::new("/tmp/into"), false);
        assert!(matches!(result, Err(FilesError::Name(..))), "{remote:?}");
    }
    assert!(sftp(&connector).downloads.lock().unwrap().is_empty());
    assert_eq!(files.transfers(), Vec::new());
}

#[tokio::test]
async fn with_concurrency_two_and_five_jobs_exactly_two_transfer_at_any_time() {
    let (connector, files) = files();
    files.set_limits(limits(2));
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(60);
    let ids: Vec<u64> = (0..5)
        .map(|n| download(&files, id, &format!("f{n}")))
        .collect();
    let mut seen_two = false;
    loop {
        let states = files.transfers();
        let transferring = states
            .iter()
            .filter(|t| t.status == TransferStatus::Transferring)
            .count();
        let queued = states
            .iter()
            .filter(|t| t.status == TransferStatus::Queued)
            .count();
        assert!(transferring <= 2, "{transferring} at once: {states:?}");
        if queued > 0 {
            assert_eq!(transferring, 2, "a slot is never left idle: {states:?}");
        }
        seen_two |= transferring == 2;
        if !states.iter().any(active) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(seen_two);
    assert_eq!(sftp(&connector).most_at_once.load(Ordering::SeqCst), 2);
    let states = files.transfers();
    assert_eq!(states.iter().map(|t| t.id).collect::<Vec<_>>(), ids);
    assert!(states.iter().all(|t| t.status == TransferStatus::Completed));
}

#[tokio::test]
async fn the_default_is_three_at_once_and_each_transfer_has_a_session_of_its_own() {
    let (connector, files) = files();
    assert_eq!(files.limits().concurrent, 3);
    let id = open(&files).await;
    let fake = sftp(&connector);
    *fake.delay.lock().unwrap() = Duration::from_millis(40);
    for n in 0..8 {
        download(&files, id, &format!("f{n}"));
    }
    settle(&files).await;
    assert_eq!(fake.most_at_once.load(Ordering::SeqCst), 3);
    // One session for browsing, then one per transfer on the shared
    // connection: the connection is made once.
    assert_eq!(connector.made.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_raised_limit_starts_items_at_once_and_a_lowered_one_stops_none() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(400);
    let ids: Vec<u64> = (0..4)
        .map(|n| download(&files, id, &format!("f{n}")))
        .collect();
    until(&files, ids[0], |t| t.status == TransferStatus::Transferring).await;
    let count = |files: &Files| {
        files
            .transfers()
            .iter()
            .filter(|t| t.status == TransferStatus::Transferring)
            .count()
    };
    assert_eq!(count(&files), 1);
    files.set_limits(limits(3));
    assert_eq!(count(&files), 3, "raising it promotes queued items at once");
    files.set_limits(limits(1));
    assert_eq!(count(&files), 3, "lowering it interrupts nothing");
    let states = settle(&files).await;
    assert!(states.iter().all(|t| t.status == TransferStatus::Completed));
    assert_eq!(sftp(&connector).most_at_once.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn pause_keeps_the_part_file_and_resume_continues_from_it() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_millis(600);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 20).await;
    files.pause(transfer).unwrap();
    let paused = until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    let part = fake.part.lock().unwrap().expect("the part file stays");
    assert!((20..100).contains(&part), "{part}");
    assert_eq!(paused.progress.done, part);
    assert_eq!(
        paused.resume,
        Some(Start::Resume { offset: part }),
        "the row says where it resumes"
    );
    *fake.delay.lock().unwrap() = Duration::ZERO;
    files.resume(transfer).unwrap();
    let done = until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(done.progress.resumed_from, part, "continued, not restarted");
    assert_eq!(done.progress.done, 100);
    assert_eq!(done.progress.total, 100);
    assert_eq!(*fake.part.lock().unwrap(), None, "nothing is left behind");
    let jobs = fake.downloads.lock().unwrap().clone();
    assert!(jobs.iter().all(|j| j.resume), "{jobs:?}");
}

#[tokio::test]
async fn a_paused_transfer_holds_no_slot() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let first = download(&files, id, "a");
    let second = download(&files, id, "b");
    until(&files, first, |t| t.progress.done >= 1).await;
    assert_eq!(get(&files, second).status, TransferStatus::Queued);
    files.pause(first).unwrap();
    until(&files, first, |t| t.status == TransferStatus::Paused).await;
    until(&files, second, |t| t.status == TransferStatus::Transferring).await;
    assert_eq!(get(&files, first).status, TransferStatus::Paused);
    files.cancel_many(&[first, second]);
    settle(&files).await;
}

#[tokio::test]
async fn where_resume_is_impossible_the_item_says_it_must_transfer_again() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.restart.store(true, Ordering::SeqCst);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_millis(600);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 20).await;
    files.pause(transfer).unwrap();
    let paused = until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    assert_eq!(paused.resume, Some(Start::Fresh));
    *fake.delay.lock().unwrap() = Duration::ZERO;
    files.resume(transfer).unwrap();
    let done = until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(done.progress.resumed_from, 0);
    assert_eq!(done.progress.done, 100);
    assert_eq!(done.resume, None, "a finished row has no resume note");
}

#[tokio::test]
async fn pausing_a_queued_item_keeps_its_place_and_a_resume_runs_it_in_order() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(100);
    let a = download(&files, id, "a");
    let b = download(&files, id, "b");
    let c = download(&files, id, "c");
    files.pause(b).unwrap();
    assert_eq!(get(&files, b).status, TransferStatus::Paused);
    until(&files, c, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(get(&files, a).status, TransferStatus::Completed);
    assert_eq!(get(&files, b).status, TransferStatus::Paused);
    files.resume(b).unwrap();
    until(&files, b, |t| t.status == TransferStatus::Completed).await;
    assert!(matches!(
        files.resume(b),
        Err(FilesError::Transition(
            TransferTransitionError::Illegal { .. }
        ))
    ));
    assert!(matches!(files.pause(999), Err(FilesError::NoTransfer)));
}

#[tokio::test]
async fn a_transfer_goes_on_when_the_session_that_queued_it_closes() {
    let (connector, files) = files();
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(100);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| {
        t.status == TransferStatus::Transferring
    })
    .await;
    files.close(id);
    assert!(matches!(files.sftp(id), Err(FilesError::NoSession)));
    let states = settle(&files).await;
    assert_eq!(states[0].status, TransferStatus::Completed);
    assert!(matches!(
        files.download(id, "/srv/x", Path::new("/tmp"), true),
        Err(FilesError::NoSession)
    ));
}

#[tokio::test]
async fn a_link_drop_during_a_transfer_never_yields_completed() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    fake.cut.store(100, Ordering::SeqCst);
    let transfer = download(&files, id, "big");
    let failed = loop {
        let t = get(&files, transfer);
        assert_ne!(t.status, TransferStatus::Completed, "{t:?}");
        if t.status == TransferStatus::Failed {
            break t;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    assert!(
        failed.cause.as_deref().unwrap().contains("closed"),
        "{failed:?}"
    );
    assert!(failed.progress.done < failed.progress.total);
    assert_eq!(
        fake.downloads.lock().unwrap().len(),
        4,
        "first try and three more"
    );
    // A part file stays for a resume, and the row says so.
    assert!(
        matches!(failed.resume, Some(Start::Resume { .. })),
        "{failed:?}"
    );
}

#[tokio::test]
async fn a_dropped_connection_logs_in_again_and_resumes_from_the_part_file() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    fake.cut.store(2, Ordering::SeqCst);
    let transfer = download(&files, id, "big");
    let states = settle(&files).await;
    assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
    assert_eq!(fake.downloads.lock().unwrap().len(), 3);
    assert_eq!(states[0].progress.done, 40);
    assert_eq!(get(&files, transfer).progress.resumed_from, 20);
}

#[tokio::test]
async fn a_dropped_connection_logs_in_again_and_resumes() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.drops.store(2, Ordering::SeqCst);
    files
        .download(id, "/srv/big", Path::new("/tmp"), true)
        .unwrap();
    let states = settle(&files).await;
    assert_eq!(states[0].status, TransferStatus::Completed);
    // Twice dropped, then through: the same job three times.
    assert_eq!(fake.downloads.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_connection_that_keeps_dropping_fails_the_transfer_after_three_tries() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.drops.store(100, Ordering::SeqCst);
    files
        .upload(id, Path::new("/tmp/f"), "/srv", true, "/tmp/state".into())
        .unwrap();
    let states = settle(&files).await;
    assert!(
        matches!(states[0].status, TransferStatus::Failed)
            && states[0].cause.as_deref().unwrap().contains("closed"),
        "{:?}",
        states[0]
    );
    assert_eq!(
        fake.uploads.lock().unwrap().len(),
        4,
        "the first try and three more"
    );
}

#[tokio::test]
async fn a_failed_login_while_reconnecting_uses_the_tries_left() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.drops.store(2, Ordering::SeqCst);
    // The live connection goes away and the network is down at first.
    connector.made.lock().unwrap()[0].drop_link();
    connector.unreachable.store(true, Ordering::SeqCst);
    files
        .download(id, "/srv/big", Path::new("/tmp"), true)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(8)).await;
    connector.unreachable.store(false, Ordering::SeqCst);
    let states = settle_within(&files, Duration::from_secs(5)).await;
    assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
}

#[tokio::test]
async fn a_failed_transfer_names_its_cause_and_retry_resumes_from_the_part_file() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("no space left on the server".into());
    let transfer = download(&files, id, "big");
    let failed = until(&files, transfer, |t| t.status == TransferStatus::Failed).await;
    assert!(
        failed.cause.as_deref().unwrap().contains("no space left"),
        "{failed:?}"
    );
    assert_eq!(failed.resume, Some(Start::Resume { offset: 20 }));
    files.retry(transfer).unwrap();
    let done = until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(done.progress.resumed_from, 20);
    assert_eq!(done.cause, None);
    assert_eq!(fake.downloads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn retry_transfers_the_file_again_where_the_plan_says_resume_is_impossible() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("reset by peer".into());
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.status == TransferStatus::Failed).await;
    // The source changed since: the plan no longer allows a resume.
    fake.restart.store(true, Ordering::SeqCst);
    files.retry(transfer).unwrap();
    let done = until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(done.progress.resumed_from, 0);
    assert_eq!(done.progress.done, 40);
    assert!(matches!(
        files.retry(transfer),
        Err(FilesError::Transition(
            TransferTransitionError::Illegal { .. }
        ))
    ));
}

async fn pending(fake: &FakeSftp, discards: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.discards.lock().unwrap().len() < discards {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("part files were removed");
}

#[tokio::test]
async fn cancelling_a_running_or_waiting_transfer_removes_its_part_file() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let running = download(&files, id, "big");
    let waiting = download(&files, id, "next");
    until(&files, running, |t| t.progress.done >= 1).await;
    assert!(fake.part.lock().unwrap().is_some());
    assert!(files.cancel(running));
    assert!(files.cancel(waiting));
    let states = settle(&files).await;
    assert!(states.iter().all(|t| t.status == TransferStatus::Cancelled));
    // The waiting item never ran: it has no part file to remove.
    pending(&fake, 1).await;
    assert_eq!(*fake.part.lock().unwrap(), None);
    assert!(!files.cancel(running), "already finished");
    assert!(!files.cancel(999));
}

#[tokio::test]
async fn cancelling_a_group_cancels_each_member_and_removes_part_files() {
    let (connector, files) = files();
    files.set_limits(limits(2));
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let ids: Vec<u64> = (0..5)
        .map(|n| download(&files, id, &format!("f{n}")))
        .collect();
    until(&files, ids[1], |t| t.progress.done >= 1).await;
    // One more is paused, and one is not part of the group.
    files.pause(ids[4]).unwrap();
    let group = &ids[..4];
    assert_eq!(files.cancel_many(group), 4);
    let states = settle(&files).await;
    for t in &states {
        let expected = if t.id == ids[4] {
            TransferStatus::Paused
        } else {
            TransferStatus::Cancelled
        };
        assert_eq!(t.status, expected, "{t:?}");
    }
    // Two ran and have part files. The two still waiting never did.
    // The fake keeps one part file, so only calls are counted here.
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.discard_calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("both running items discarded");
    assert_eq!(files.cancel_many(group), 0, "nothing left to cancel");
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), 2);
    // Nothing is queued behind the cancelled items either.
    assert_eq!(fake.most_at_once.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn clearing_the_history_removes_rows_and_no_file() {
    let dir = std::env::temp_dir().join(format!("tauminus-clear-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("done.bin");
    std::fs::write(&kept, b"transferred").unwrap();
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    files.download(id, "/srv/done.bin", &dir, true).unwrap();
    let failing = download(&files, id, "bad");
    until(&files, failing, |t| t.status == TransferStatus::Completed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let bad = download(&files, id, "worse");
    until(&files, bad, |t| t.status == TransferStatus::Failed).await;
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let paused = download(&files, id, "later");
    until(&files, paused, |t| t.status == TransferStatus::Transferring).await;
    files.pause(paused).unwrap();
    until(&files, paused, |t| t.status == TransferStatus::Paused).await;
    let part = *fake.part.lock().unwrap();
    assert_eq!(files.clear_history(), 3, "two Completed and one Failed");
    let left = files.transfers();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].status, TransferStatus::Paused);
    assert_eq!(std::fs::read(&kept).unwrap(), b"transferred");
    assert!(
        fake.discards.lock().unwrap().is_empty(),
        "no file was removed"
    );
    assert_eq!(*fake.part.lock().unwrap(), part);
    assert_eq!(files.clear_history(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_history_setting_keeps_the_newest_finished_rows() {
    let (_, files) = files();
    let id = open(&files).await;
    for n in 0..5 {
        let transfer = download(&files, id, &format!("f{n}"));
        until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
        ack_all(&files);
    }
    files.set_limits(TransferLimits {
        history_keep: 2,
        ..TransferLimits::default()
    });
    let names: Vec<_> = files.transfers().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["f3", "f4"]);
    let next = download(&files, id, "f5");
    until(&files, next, |t| t.status == TransferStatus::Completed).await;
    ack_all(&files);
    assert_eq!(
        files.transfers().len(),
        2,
        "kept to the setting as items end"
    );
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    assert_eq!(files.transfers(), Vec::new());
}

#[tokio::test(start_paused = true)]
async fn speed_and_time_left_are_absent_before_three_seconds_of_samples() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(20);
    let transfer = download(&files, id, "big");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let early = get(&files, transfer);
    assert_eq!(early.status, TransferStatus::Transferring);
    assert_eq!((early.speed, early.seconds_left), (None, None));
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let later = get(&files, transfer);
    let speed = later.speed.expect("speed after 3 s of samples");
    assert!(
        (40..=60).contains(&speed),
        "1000 bytes in 20 s is 50 a second: {speed}"
    );
    let left = later.seconds_left.expect("time left");
    assert!((14..=18).contains(&left), "{left}");
    tokio::time::sleep(Duration::from_secs(30)).await;
    let done = get(&files, transfer);
    assert_eq!(done.status, TransferStatus::Completed);
    assert_eq!((done.speed, done.seconds_left), (None, None));
}

#[tokio::test]
async fn a_quick_transfer_never_shows_a_speed() {
    let (_, files) = files();
    let id = open(&files).await;
    let transfer = download(&files, id, "small");
    let done = until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!((done.speed, done.seconds_left), (None, None));
}

#[tokio::test]
async fn sessions_are_bounded() {
    let (_, files) = files();
    for _ in 0..MAX_SESSIONS {
        open(&files).await;
    }
    let more = files.open(&login("db", "db.internal"), prompter()).await;
    assert!(matches!(more, Err(FilesError::TooManySessions)));
}

#[tokio::test]
async fn two_downloads_to_one_local_file_are_not_run_together() {
    let (connector, files) = files();
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(50);
    files
        .download(id, "/srv/a.log", Path::new("/tmp"), true)
        .unwrap();
    let again = files.download(id, "/var/a.log", Path::new("/tmp"), true);
    assert!(matches!(again, Err(FilesError::Busy(_))), "{again:?}");
    settle(&files).await;
    // Once the first ends, the file may be downloaded again.
    files
        .download(id, "/var/a.log", Path::new("/tmp"), true)
        .unwrap();
    settle(&files).await;
}

#[tokio::test]
async fn a_paused_download_keeps_its_target_so_the_same_file_is_not_added_twice() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "a.log");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    let again = files.download(id, "/srv/a.log", Path::new("/tmp/into"), true);
    assert!(matches!(again, Err(FilesError::Busy(_))), "{again:?}");
    assert!(files.cancel(transfer));
    until(&files, transfer, |t| t.status == TransferStatus::Cancelled).await;
    queue_again(&files, id, "a.log").await;
}

/// Adds the file again once a cancelled item has let go of it.
async fn queue_again(files: &Files, id: u64, name: &str) -> u64 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match files.download(id, &format!("/srv/{name}"), Path::new("/tmp/into"), true) {
                Err(FilesError::Busy(_)) => tokio::time::sleep(Duration::from_millis(2)).await,
                other => return other.unwrap(),
            }
        }
    })
    .await
    .expect("the target is free again")
}

#[tokio::test]
async fn two_uploads_to_one_remote_file_are_not_run_together() {
    let (connector, files) = files();
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(50);
    files
        .upload(id, Path::new("/tmp/a/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    let again = files.upload(id, Path::new("/tmp/b/x"), "/srv", true, "/tmp/s".into());
    assert!(matches!(again, Err(FilesError::Busy(_))), "{again:?}");
    settle(&files).await;
}

#[tokio::test]
async fn a_refused_login_fails_every_waiting_item_of_the_host_once() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.drops.store(100, Ordering::SeqCst);
    connector.made.lock().unwrap()[0].drop_link();
    // Every new login is cancelled, as a user closing the prompt.
    connector.refuse.store(true, Ordering::SeqCst);
    for n in 0..5 {
        download(&files, id, &format!("f{n}"));
    }
    let states = settle(&files).await;
    assert!(
        states
            .iter()
            .all(|t| t.status == TransferStatus::Failed && t.cause.is_some()),
        "{states:?}"
    );
    // One login was tried for the host, not one per transfer.
    assert_eq!(connector.logins(), 1, "only the first login succeeded");
    assert!(fake.downloads.lock().unwrap().is_empty());
    // A retry is a user action: it clears the verdict and logs in again.
    connector.refuse.store(false, Ordering::SeqCst);
    files.retry(states[0].id).unwrap();
    let again = until(&files, states[0].id, |t| {
        t.status == TransferStatus::Completed
    })
    .await;
    assert_eq!(again.progress.done, again.progress.total);
    assert_eq!(connector.logins(), 2);
}

#[tokio::test]
async fn a_refusal_for_one_host_leaves_the_items_of_another_alone() {
    let (connector, files) = files();
    let first = open(&files).await;
    let other = files
        .open(&login("web", "web.internal"), prompter())
        .await
        .unwrap();
    connector.made.lock().unwrap()[0].drop_link();
    connector.refuse.store(true, Ordering::SeqCst);
    let db = download(&files, first, "a");
    let web = download(&files, other, "b");
    until(&files, db, |t| t.status == TransferStatus::Failed).await;
    until(&files, web, |t| t.status == TransferStatus::Completed).await;
}

#[test]
fn a_part_file_note_is_about_the_same_source_as_the_record_rules() {
    // The record rules live in the domain; the queue only shows their answer.
    let now = Source {
        host: "db".into(),
        path: "/srv/a".into(),
        size: 10,
        modified: 5,
    };
    assert_eq!(
        tauminus_domain::plan(Some(&now), &now, 4),
        Start::Resume { offset: 4 }
    );
    assert_eq!(tauminus_domain::plan(None, &now, 4), Start::Fresh);
}

#[tokio::test]
async fn cancelling_a_paused_item_removes_its_part_files_even_with_no_history_kept() {
    let (connector, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    assert!(fake.part.lock().unwrap().is_some());
    assert!(files.cancel(transfer));
    pending(&fake, 1).await;
    assert_eq!(*fake.part.lock().unwrap(), None);
}

#[tokio::test]
async fn cancelling_an_old_failed_row_leaves_the_files_of_a_newer_transfer() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let old = download(&files, id, "big");
    until(&files, old, |t| t.status == TransferStatus::Failed).await;
    // The same file is added again and is under way.
    *fake.delay.lock().unwrap() = Duration::from_secs(10);
    let newer = download(&files, id, "big");
    until(&files, newer, |t| t.progress.done >= 600).await;
    assert!(files.cancel(old));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        fake.discards.lock().unwrap().is_empty(),
        "{:?}",
        fake.discards
    );
    assert!(
        fake.part.lock().unwrap().is_some(),
        "the newer part file stays"
    );
    assert!(files.cancel(newer));
}

#[tokio::test]
async fn a_cancelled_target_stays_busy_until_its_part_files_are_gone() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(150);
    assert!(files.cancel(transfer));
    let again = files.download(id, "/srv/big", Path::new("/tmp/into"), true);
    assert!(matches!(again, Err(FilesError::Busy(_))), "{again:?}");
    pending(&fake, 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    *fake.delay.lock().unwrap() = Duration::ZERO;
    files
        .download(id, "/srv/big", Path::new("/tmp/into"), true)
        .unwrap();
    settle(&files).await;
}

#[tokio::test]
async fn a_cancel_that_arrives_while_a_pause_ends_still_removes_the_part_files() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.plan_delay.lock().unwrap() = Duration::from_millis(200);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    // The worker stopped and is now asking for the resume plan.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(get(&files, transfer).stopping);
    assert!(files.cancel(transfer));
    pending(&fake, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(get(&files, transfer).status, TransferStatus::Cancelled);
    assert_eq!(*fake.part.lock().unwrap(), None);
    // The target is free again.
    *fake.plan_delay.lock().unwrap() = Duration::ZERO;
    *fake.delay.lock().unwrap() = Duration::ZERO;
    let again = queue_again(&files, id, "big").await;
    until(&files, again, |t| t.status == TransferStatus::Completed).await;
}

#[tokio::test]
async fn a_cancel_never_logs_in_or_asks() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let running = download(&files, id, "a");
    let queued = {
        files.set_limits(limits(1));
        download(&files, id, "b")
    };
    until(&files, running, |t| t.progress.done >= 1).await;
    files.pause(running).unwrap();
    until(&files, running, |t| t.status == TransferStatus::Paused).await;
    // No browse session and no live connection: nothing to ask.
    files.close(id);
    connector.made.lock().unwrap()[0].drop_link();
    connector.refuse.store(true, Ordering::SeqCst);
    files.cancel_many(&[running, queued]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(connector.logins(), 1, "no login was tried");
    for t in files.transfers() {
        assert_eq!(t.status, TransferStatus::Cancelled, "{t:?}");
    }
}

#[tokio::test]
async fn a_session_a_transfer_leaves_serves_the_next_one_of_the_host() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    for n in 0..5 {
        let transfer = download(&files, id, &format!("f{n}"));
        until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    }
    // One for browsing and one for all five transfers.
    let opens = connector.made.lock().unwrap()[0]
        .sftp_opens
        .load(Ordering::SeqCst);
    assert_eq!(opens, 2);
    // Idle sessions close after a while.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let transfer = download(&files, id, "late");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    let opens = connector.made.lock().unwrap()[0]
        .sftp_opens
        .load(Ordering::SeqCst);
    assert_eq!(opens, 3);
}

#[tokio::test]
async fn a_session_that_died_while_idle_costs_no_try() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    let first = download(&files, id, "a");
    until(&files, first, |t| t.status == TransferStatus::Completed).await;
    // The idle session fails once, then three tries fail, then one goes through.
    let fake = sftp(&connector);
    fake.drops.store(4, Ordering::SeqCst);
    let second = download(&files, id, "b");
    let done = until(&files, second, |t| {
        matches!(t.status, TransferStatus::Completed | TransferStatus::Failed)
    })
    .await;
    assert_eq!(done.status, TransferStatus::Completed, "{done:?}");
}

#[tokio::test]
async fn a_group_is_bounded_and_counts_each_item_once() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_secs(60);
    let a = download(&files, id, "a");
    let b = download(&files, id, "b");
    let many: Vec<u64> = std::iter::repeat_n(b, 5_000).chain([a]).collect();
    assert_eq!(files.cancel_many(&many), 1, "the repeats are one item");
    assert_eq!(files.cancel_many(&[a]), 1);
}

#[tokio::test]
async fn set_limits_never_stops_the_queue() {
    let (_, files) = files();
    files.set_limits(TransferLimits {
        concurrent: 0,
        history_keep: 9_999,
    });
    assert_eq!(files.limits().concurrent, 1);
    assert_eq!(files.limits().history_keep, 200);
    let id = open(&files).await;
    let transfer = download(&files, id, "a");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
}

mod host_to_host {
    use super::*;
    use crate::fakes::FakeFile;

    /// Two hosts, a browse session on each, and a file on the first.
    async fn two_hosts(size: usize) -> (Arc<FakeConnector>, Files, u64, u64) {
        let (connector, files) = files();
        let from = open(&files).await;
        let to = files
            .open(&login("web", "web.internal"), prompter())
            .await
            .unwrap();
        let data: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
        connector.made.lock().unwrap()[0]
            .sftp
            .store
            .files
            .lock()
            .unwrap()
            .insert(
                "/srv/a.bin".into(),
                FakeFile {
                    data,
                    modified: Some(77),
                    mode: Some(0o600),
                },
            );
        (connector, files, from, to)
    }

    fn side(connector: &FakeConnector, n: usize) -> Arc<crate::fakes::FakeConnection> {
        Arc::clone(&connector.made.lock().unwrap()[n])
    }

    #[tokio::test]
    async fn a_copy_between_two_hosts_lands_with_its_mode_and_time() {
        let (connector, files, from, to) = two_hosts(300_000).await;
        files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/state".into())
            .unwrap();
        let states = settle(&files).await;
        assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
        assert_eq!(states[0].direction, Direction::Copy);
        assert_eq!(states[0].name, "a.bin");
        assert_eq!(states[0].source, "db:/srv/a.bin");
        assert_eq!(states[0].destination, "web:/out/a.bin");
        assert_eq!(states[0].progress.done, 300_000);
        let landed = side(&connector, 1).sftp.store.files.lock().unwrap()["/out/a.bin"].clone();
        assert_eq!(landed.data.len(), 300_000);
        assert_eq!(landed.mode, Some(0o600));
        assert_eq!(landed.modified, Some(77));
    }

    #[tokio::test]
    async fn a_copy_holds_one_session_per_side() {
        let (connector, files, from, to) = two_hosts(1000).await;
        files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/state".into())
            .unwrap();
        settle(&files).await;
        // The browse session and the copy's own, on each host.
        assert_eq!(side(&connector, 0).sftp_opens.load(Ordering::SeqCst), 2);
        assert_eq!(side(&connector, 1).sftp_opens.load(Ordering::SeqCst), 2);
        assert_eq!(connector.logins(), 2);
    }

    #[tokio::test]
    async fn a_copy_inside_one_host_works_the_same_way() {
        let (connector, files) = files();
        let id = open(&files).await;
        let fake = sftp(&connector);
        fake.store.files.lock().unwrap().insert(
            "/srv/a.bin".into(),
            FakeFile {
                data: vec![7; 5000],
                modified: Some(1),
                mode: Some(0o644),
            },
        );
        files
            .copy(id, "/srv/a.bin", id, "/srv/copy", false, "/tmp/s".into())
            .unwrap();
        let states = settle(&files).await;
        assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
        assert_eq!(
            fake.store.files.lock().unwrap()["/srv/copy/a.bin"]
                .data
                .len(),
            5000
        );
        // Browse, then one per side.
        assert_eq!(side(&connector, 0).sftp_opens.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_name_that_would_leave_the_folder_is_refused_before_anything_runs() {
        let (_, files, from, to) = two_hosts(10).await;
        for path in ["/srv/..", "/srv/.", "/srv/a\nb"] {
            let result = files.copy(from, path, to, "/out", false, "/tmp/s".into());
            assert!(matches!(result, Err(FilesError::Name(..))), "{path:?}");
        }
        assert_eq!(files.transfers(), Vec::new());
    }

    #[tokio::test]
    async fn a_pause_keeps_the_part_file_and_a_resume_continues_from_it() {
        let size = 6 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        let (src, dst) = (side(&connector, 0), side(&connector, 1));
        dst.sftp.size.store(size as u64, Ordering::SeqCst);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(40);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| t.progress.done >= 512 * 1024).await;
        files.pause(id).unwrap();
        let paused = until(&files, id, |t| t.status == TransferStatus::Paused).await;
        let acked = dst.sftp.store.parts.lock().unwrap()["/out/a.bin"].acked;
        assert!(acked > 0 && acked < size as u64, "{acked}");
        assert_eq!(paused.resume, Some(Start::Resume { offset: acked }));
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::ZERO;
        files.resume(id).unwrap();
        let done = until(&files, id, |t| t.status == TransferStatus::Completed).await;
        assert_eq!(
            done.progress.resumed_from, acked,
            "continued, not restarted"
        );
        assert_eq!(
            dst.sftp.store.files.lock().unwrap()["/out/a.bin"]
                .data
                .len(),
            size
        );
        assert!(dst.sftp.store.parts.lock().unwrap().is_empty());
        assert_eq!(src.sftp.store.closed_reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_cancel_removes_the_part_file_on_the_destination() {
        let size = 6 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        let dst = side(&connector, 1);
        dst.sftp.size.store(size as u64, Ordering::SeqCst);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(40);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| t.progress.done >= 512 * 1024).await;
        files.pause(id).unwrap();
        until(&files, id, |t| t.status == TransferStatus::Paused).await;
        assert!(files.cancel(id));
        until(&files, id, |t| t.status == TransferStatus::Cancelled).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dst.sftp.store.parts.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the part file goes");
        let discards = dst.sftp.discards.lock().unwrap().clone();
        assert!(matches!(discards[0], TransferJob::Copy(_)));
    }

    #[tokio::test]
    async fn a_cancel_that_cannot_reach_the_destination_says_the_part_file_was_left() {
        let size = 6 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        let dst = side(&connector, 1);
        dst.sftp.size.store(size as u64, Ordering::SeqCst);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(40);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| t.progress.done >= 512 * 1024).await;
        files.pause(id).unwrap();
        until(&files, id, |t| t.status == TransferStatus::Paused).await;
        *dst.sftp.discard_error.lock().unwrap() = Some("closed".into());
        assert!(files.cancel(id));
        let row = until(&files, id, |t| t.leftover.is_some()).await;
        assert!(
            row.leftover.is_some_and(|l| l.contains("on the host")),
            "{:?}",
            files.transfers()
        );
        // The target is free again: the same copy can be queued.
        *dst.sftp.discard_error.lock().unwrap() = None;
        files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
    }

    #[tokio::test]
    async fn a_refused_login_on_the_source_fails_the_copy_and_a_retry_asks_again() {
        let (connector, files, from, to) = two_hosts(1000).await;
        side(&connector, 0).drop_link();
        connector.refuse.store(true, Ordering::SeqCst);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        let failed = until(&files, id, |t| t.status == TransferStatus::Failed).await;
        assert!(failed.cause.is_some());
        connector.refuse.store(false, Ordering::SeqCst);
        files.retry(id).unwrap();
        // The retry cleared the verdict: it logged in to the source again
        // (a new connection that has not the file) and asked for the file.
        let again = until(&files, id, |t| {
            t.status == TransferStatus::Failed && t.cause.as_deref() != Some("cancelled")
        })
        .await;
        assert!(
            again.cause.is_some_and(|c| c.contains("no /srv/a.bin")),
            "{:?}",
            files.transfers()
        );
        assert_eq!(connector.logins(), 3);
    }

    #[tokio::test]
    async fn a_copy_onto_its_own_source_is_refused_before_a_byte_is_read() {
        let (connector, files) = files();
        let id = open(&files).await;
        let second = open(&files).await;
        let fake = sftp(&connector);
        fake.store.files.lock().unwrap().insert(
            "/srv/f".into(),
            FakeFile {
                data: vec![1; 100],
                modified: Some(1),
                mode: Some(0o644),
            },
        );
        for (from, to, into, overwrite) in [
            (id, id, "/srv", false),
            (id, id, "/srv", true),
            (id, second, "/srv/", true),
            (id, id, "/srv/./", true),
            (id, id, "/srv/x/..", true),
            (id, id, "//srv", true),
        ] {
            let result = files.copy(from, "/srv/f", to, into, overwrite, "/tmp/s".into());
            assert!(
                matches!(result, Err(FilesError::SameFile(_))),
                "{into}: {result:?}"
            );
        }
        assert!(fake.store.reads.lock().unwrap().is_empty());
        assert_eq!(files.transfers(), Vec::new());
        // Another folder of the same host is fine.
        files
            .copy(id, "/srv/f", second, "/srv/other", true, "/tmp/s".into())
            .unwrap();
        let states = settle(&files).await;
        assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
    }

    #[tokio::test]
    async fn a_destination_the_server_resolves_to_the_source_fails_before_a_byte_is_read() {
        let (connector, files) = files();
        let id = open(&files).await;
        let fake = sftp(&connector);
        fake.store.files.lock().unwrap().insert(
            "/srv/f".into(),
            FakeFile {
                data: vec![1; 100],
                modified: Some(1),
                mode: Some(0o644),
            },
        );
        // /link is a link to /srv, and /srv/f is /data/f for the server.
        {
            let mut resolves = fake.store.resolves.lock().unwrap();
            resolves.insert("/srv/f".into(), "/data/f".into());
            resolves.insert("/link".into(), "/data".into());
        }
        files
            .copy(id, "/srv/f", id, "/link", true, "/tmp/s".into())
            .unwrap();
        let states = settle(&files).await;
        assert_eq!(states[0].status, TransferStatus::Failed, "{states:?}");
        assert!(fake.store.reads.lock().unwrap().is_empty());
        assert_eq!(
            fake.store.files.lock().unwrap().len(),
            1,
            "nothing was written"
        );
    }

    #[tokio::test]
    async fn nothing_writes_to_the_source_of_a_running_copy_and_no_copy_starts_from_a_file_being_written()
     {
        let size = 4 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        let dst = side(&connector, 1);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(60);
        files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        let upload = files.upload(from, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into());
        assert!(matches!(upload, Err(FilesError::Busy(_))), "{upload:?}");
        settle(&files).await;
        // Now an upload holds the file: a copy of it waits for it to end.
        let held = files.upload(from, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into());
        assert!(held.is_ok(), "{held:?}");
        let copy = files.copy(from, "/srv/a.bin", to, "/out2", false, "/tmp/s".into());
        assert!(matches!(copy, Err(FilesError::Busy(_))), "{copy:?}");
        settle(&files).await;
    }

    #[tokio::test]
    async fn a_retry_of_a_failed_copy_is_refused_while_an_upload_writes_its_source() {
        let (connector, files, from, to) = two_hosts(1000).await;
        let (src, dst) = (side(&connector, 0), side(&connector, 1));
        // The target exists, so the copy fails and frees its key.
        dst.sftp.store.files.lock().unwrap().insert(
            "/out/a.bin".into(),
            FakeFile {
                data: b"mine".to_vec(),
                ..FakeFile::default()
            },
        );
        let copy = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, copy, |t| t.status == TransferStatus::Failed).await;
        // An upload to the source starts, and stays live.
        *src.sftp.delay.lock().unwrap() = Duration::from_millis(600);
        let upload = files
            .upload(from, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into())
            .unwrap();
        until(&files, upload, |t| t.status == TransferStatus::Transferring).await;
        let retry = files.retry(copy);
        assert!(matches!(retry, Err(FilesError::Busy(_))), "{retry:?}");
        // A refused retry changes nothing: the row is still Failed.
        assert_eq!(get(&files, copy).status, TransferStatus::Failed);
        until(&files, upload, |t| t.status == TransferStatus::Completed).await;
        files.retry(copy).unwrap();
        settle(&files).await;
    }

    #[tokio::test]
    async fn a_retry_of_a_failed_upload_is_refused_while_a_copy_reads_its_target() {
        let (connector, files, from, to) = two_hosts(4 * 1024 * 1024).await;
        let (src, dst) = (side(&connector, 0), side(&connector, 1));
        src.sftp.size.store(10, Ordering::SeqCst);
        *src.sftp.fail.lock().unwrap() = Some("boom".into());
        let upload = files
            .upload(from, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into())
            .unwrap();
        until(&files, upload, |t| t.status == TransferStatus::Failed).await;
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(80);
        let copy = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, copy, |t| t.status == TransferStatus::Transferring).await;
        let retry = files.retry(upload);
        assert!(matches!(retry, Err(FilesError::Busy(_))), "{retry:?}");
        files.cancel(copy);
        settle(&files).await;
    }

    #[tokio::test]
    async fn every_spelling_of_one_file_collides() {
        let size = 4 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        let dst = side(&connector, 1);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(80);
        let copy = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        // Uploads onto the source of the running copy, spelled four ways.
        for into in ["/srv", "/srv/.", "/srv//", "/x/../srv", "//srv/"] {
            let upload = files.upload(from, Path::new("/tmp/a.bin"), into, true, "/tmp/s".into());
            assert!(
                matches!(upload, Err(FilesError::Busy(_))),
                "{into}: {upload:?}"
            );
        }
        files.cancel(copy);
        settle(&files).await;
        // Between two uploads to one target.
        let (connector, files) = self::files();
        let id = open(&files).await;
        *sftp(&connector).delay.lock().unwrap() = Duration::from_millis(300);
        files
            .upload(id, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into())
            .unwrap();
        for into in ["/srv/.", "/srv//", "/x/../srv", "/srv/"] {
            let again = files.upload(id, Path::new("/tmp/a.bin"), into, true, "/tmp/s".into());
            assert!(
                matches!(again, Err(FilesError::Busy(_))),
                "{into}: {again:?}"
            );
        }
        settle(&files).await;
    }

    #[tokio::test]
    async fn a_copy_row_with_no_history_kept_is_acknowledged_once_and_a_failed_one_stays() {
        let (connector, files, from, to) = two_hosts(2000).await;
        files.set_limits(TransferLimits {
            history_keep: 0,
            ..TransferLimits::default()
        });
        let dst = side(&connector, 1);
        // A failure: the target exists and may not be replaced.
        dst.sftp.store.files.lock().unwrap().insert(
            "/out/a.bin".into(),
            FakeFile {
                data: b"mine".to_vec(),
                ..FakeFile::default()
            },
        );
        let failing = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        // Wait without reading, so the outcome is first delivered below.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for _ in 0..4 {
            let rows = files.transfers();
            assert_eq!(rows.len(), 1, "a failed copy stays until it is dealt with");
            assert_eq!(rows[0].id, failing);
            assert_eq!(rows[0].direction, Direction::Copy);
            assert_eq!(rows[0].status, TransferStatus::Failed);
            assert!(rows[0].cause.is_some());
        }
        // Retry, now allowed to replace: not possible by retry (the job is
        // the same), so remove the target and retry.
        dst.sftp.store.files.lock().unwrap().remove("/out/a.bin");
        files.retry(failing).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let rows = files.transfers();
        assert_eq!(rows.len(), 1, "the success stays until it is acknowledged");
        assert_eq!(rows[0].status, TransferStatus::Completed);
        assert_eq!(files.transfers(), rows, "a read alone gives it away");
        files.acknowledge(&[(failing, rows[0].revision)]);
        assert_eq!(files.transfers(), Vec::new(), "then the setting applies");
    }

    #[tokio::test]
    async fn a_copy_row_whose_cleanup_changes_it_is_not_pruned_by_an_old_acknowledgement() {
        let size = 6 * 1024 * 1024;
        let (connector, files, from, to) = two_hosts(size).await;
        files.set_limits(TransferLimits {
            history_keep: 0,
            ..TransferLimits::default()
        });
        let dst = side(&connector, 1);
        dst.sftp.size.store(size as u64, Ordering::SeqCst);
        *dst.sftp.store.write_delay.lock().unwrap() = Duration::from_millis(40);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| t.progress.done >= 512 * 1024).await;
        files.pause(id).unwrap();
        until(&files, id, |t| t.status == TransferStatus::Paused).await;
        *dst.sftp.discard_error.lock().unwrap() = Some("closed".into());
        assert!(files.cancel(id));
        let row = until(&files, id, |t| t.leftover.is_some()).await;
        // What the view applied before the note came is stale now.
        files.acknowledge(&[(id, row.revision.saturating_sub(1))]);
        assert_eq!(files.transfers().len(), 1, "the row with a note stays");
        files.acknowledge(&[(id, row.revision)]);
        assert_eq!(files.transfers(), Vec::new());
    }

    #[tokio::test]
    async fn a_lost_link_during_the_same_file_check_is_retried_by_the_queue() {
        let (connector, files) = files();
        let id = open(&files).await;
        let fake = sftp(&connector);
        fake.store.files.lock().unwrap().insert(
            "/srv/f".into(),
            FakeFile {
                data: vec![1; 100],
                modified: Some(1),
                mode: Some(0o644),
            },
        );
        fake.store.canon_lost.store(1, Ordering::SeqCst);
        files
            .copy(id, "/srv/f", id, "/srv/other", true, "/tmp/s".into())
            .unwrap();
        let states = settle(&files).await;
        assert_eq!(states[0].status, TransferStatus::Completed, "{states:?}");
    }

    #[tokio::test]
    async fn a_copy_carries_its_own_owner_token_to_the_adapter() {
        let (connector, files, from, to) = two_hosts(1000).await;
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        settle(&files).await;
        let opened = side(&connector, 1)
            .sftp
            .store
            .opened
            .lock()
            .unwrap()
            .clone();
        assert_eq!(opened[0].owner, files.owner_token(id));
        assert_ne!(opened[0].owner, 0);
    }

    #[tokio::test]
    async fn a_refused_retry_leaks_no_key() {
        let (connector, files, from, to) = two_hosts(1000).await;
        let (src, dst) = (side(&connector, 0), side(&connector, 1));
        dst.sftp.store.files.lock().unwrap().insert(
            "/out/a.bin".into(),
            FakeFile {
                data: b"mine".to_vec(),
                ..FakeFile::default()
            },
        );
        let copy = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, copy, |t| t.status == TransferStatus::Failed).await;
        *src.sftp.delay.lock().unwrap() = Duration::from_millis(500);
        let upload = files
            .upload(from, Path::new("/tmp/a.bin"), "/srv", true, "/tmp/s".into())
            .unwrap();
        until(&files, upload, |t| t.status == TransferStatus::Transferring).await;
        assert!(matches!(files.retry(copy), Err(FilesError::Busy(_))));
        // The refused retry took the copy's target and must have given it
        // back: an upload to it, and another copy to it, are not Busy.
        let up = files.upload(to, Path::new("/tmp/a.bin"), "/out", true, "/tmp/s".into());
        assert!(up.is_ok(), "{up:?}");
        settle(&files).await;
        let again = files.copy(from, "/srv/a.bin", to, "/out", true, "/tmp/s".into());
        assert!(again.is_ok(), "{again:?}");
        settle(&files).await;
    }

    #[tokio::test]
    async fn a_pause_while_the_source_is_being_opened_frees_the_slot_and_a_resume_goes_on() {
        let (connector, files, from, to) = two_hosts(5000).await;
        files.set_limits(limits(1));
        let src = side(&connector, 0);
        src.sftp.store.stall_open_read.store(true, Ordering::SeqCst);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| t.status == TransferStatus::Transferring).await;
        // Another transfer waits for the one slot.
        let waiting = files
            .upload(
                to,
                Path::new("/tmp/other.bin"),
                "/out",
                true,
                "/tmp/s".into(),
            )
            .unwrap();
        files.pause(id).unwrap();
        // Paused at once, though the open would never have answered.
        until(&files, id, |t| t.status == TransferStatus::Paused).await;
        until(&files, waiting, |t| t.status == TransferStatus::Completed).await;
        src.sftp
            .store
            .stall_open_read
            .store(false, Ordering::SeqCst);
        files.resume(id).unwrap();
        until(&files, id, |t| t.status == TransferStatus::Completed).await;
        assert!(
            side(&connector, 1)
                .sftp
                .store
                .parts
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_cancel_while_the_destination_is_being_opened_frees_the_slot_and_the_key() {
        let (connector, files, from, to) = two_hosts(5000).await;
        files.set_limits(limits(1));
        let dst = side(&connector, 1);
        dst.sftp
            .store
            .stall_open_write
            .store(true, Ordering::SeqCst);
        let id = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, id, |t| {
            t.status == TransferStatus::Transferring
                && !dst.sftp.store.opened.lock().unwrap().is_empty()
        })
        .await;
        assert!(files.cancel(id));
        until(&files, id, |t| t.status == TransferStatus::Cancelled).await;
        assert!(dst.sftp.store.parts.lock().unwrap().is_empty());
        dst.sftp
            .store
            .stall_open_write
            .store(false, Ordering::SeqCst);
        // The key and the slot are free: the same copy runs.
        let again = files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        until(&files, again, |t| t.status == TransferStatus::Completed).await;
    }

    #[tokio::test]
    async fn two_copies_to_one_target_are_not_queued_together() {
        let (_, files, from, to) = two_hosts(10).await;
        files
            .copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into())
            .unwrap();
        let again = files.copy(from, "/srv/a.bin", to, "/out", false, "/tmp/s".into());
        assert!(matches!(again, Err(FilesError::Busy(_))), "{again:?}");
        settle(&files).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_leaves_the_item_transferring_with_a_note_until_it_fails() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    fake.cut.store(100, Ordering::SeqCst);
    let transfer = download(&files, id, "big");
    let mut noted = false;
    loop {
        let t = get(&files, transfer);
        assert_ne!(t.status, TransferStatus::Completed);
        if t.status == TransferStatus::Transferring && t.note.is_some() {
            noted = true;
            assert!(
                t.note
                    .as_deref()
                    .unwrap()
                    .contains("Waiting for the connection")
            );
        }
        if t.status == TransferStatus::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(noted, "it said it was waiting for the connection");
}

#[tokio::test]
async fn pause_resume_cancel_and_retry_never_run_more_than_the_limit() {
    let (connector, files) = files();
    files.set_limits(limits(2));
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(100, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_millis(300);
    // The first transfer to start fails half way, to be retried.
    *fake.fail.lock().unwrap() = Some("boom".into());
    let ids: Vec<u64> = (0..5)
        .map(|n| download(&files, id, &format!("f{n}")))
        .collect();
    let watch = {
        let (files, ids) = (files.inner.clone(), ids.clone());
        async move {
            let files = Files { inner: files };
            loop {
                let busy = files
                    .transfers()
                    .iter()
                    .filter(|t| t.status == TransferStatus::Transferring)
                    .count();
                assert!(busy <= 2, "{busy} at once");
                if files.transfers().iter().all(|t| !active(t)) && !ids.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    };
    let script = async {
        let first = until(&files, ids[0], |t| t.status == TransferStatus::Failed).await;
        files.retry(first.id).unwrap();
        let _ = files.pause(ids[1]);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = files.resume(ids[1]);
        let _ = files.cancel(ids[2]);
        let _ = files.pause(ids[3]);
        let _ = files.resume(ids[3]);
        let _ = files.pause(ids[3]);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = files.resume(ids[3]);
        let _ = files.cancel(ids[4]);
        // A pause still on its way refused a resume: finish the job.
        for _ in 0..200 {
            let mut paused = false;
            for t in files.transfers() {
                if t.status == TransferStatus::Paused {
                    paused = true;
                    let _ = files.resume(t.id);
                }
            }
            if !paused {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::join!(script, watch);
    assert!(
        fake.most_at_once.load(Ordering::SeqCst) <= 2,
        "the instrumented maximum is {}",
        fake.most_at_once.load(Ordering::SeqCst)
    );
    let states = files.transfers();
    assert!(
        states.iter().all(|t| matches!(
            t.status,
            TransferStatus::Completed | TransferStatus::Cancelled
        )),
        "{states:?}"
    );
}

/// Starts a download that has run, then cancels it while `discard` is slow.
async fn cancel_during_discard(files: &Files, fake: &FakeSftp, id: u64) -> u64 {
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(300);
    let transfer = download(files, id, "big");
    until(files, transfer, |t| t.progress.done >= 1).await;
    assert!(files.cancel(transfer));
    until(files, transfer, |t| t.status == TransferStatus::Cancelled).await;
    transfer
}

#[tokio::test]
async fn a_row_cleared_during_a_discard_still_frees_its_target() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    cancel_during_discard(&files, &fake, id).await;
    assert_eq!(files.clear_history(), 1);
    pending(&fake, 1).await;
    *fake.delay.lock().unwrap() = Duration::ZERO;
    queue_again(&files, id, "big").await;
}

#[tokio::test]
async fn a_row_pruned_during_a_discard_frees_its_target() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    files.set_limits(TransferLimits {
        history_keep: 5,
        ..TransferLimits::default()
    });
    cancel_during_discard(&files, &fake, id).await;
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    // A row being cleaned is not pruned, so its warning can still arrive.
    assert!(files.transfers().iter().any(|t| t.cleaning));
    pending(&fake, 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Read after the cleaning, and acknowledged: then it goes.
    assert_eq!(files.transfers().len(), 1);
    ack_all(&files);
    assert_eq!(files.transfers(), Vec::new());
    *fake.delay.lock().unwrap() = Duration::ZERO;
    queue_again(&files, id, "big").await;
}

#[tokio::test]
async fn a_worker_that_panics_after_finishing_frees_its_target_and_slot() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    fake.discard_panics.store(true, Ordering::SeqCst);
    let transfer = download(&files, id, "big");
    let other = download(&files, id, "other");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    // What starts next moves at once.
    *fake.delay.lock().unwrap() = Duration::ZERO;
    assert!(files.cancel(transfer));
    // The panic comes in the discard, after the worker finished the item.
    until(&files, transfer, |t| t.status == TransferStatus::Cancelled).await;
    fake.discard_panics.store(false, Ordering::SeqCst);
    // The slot is free for the next item and the target for a new one.
    until(&files, other, |t| t.status == TransferStatus::Completed).await;
    queue_again(&files, id, "big").await;
}

#[tokio::test]
async fn a_discard_that_cannot_reach_the_host_says_so_and_is_tried_on_the_next_session() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    *fake.discard_error.lock().unwrap() = Some("closed".into());
    assert!(files.cancel(transfer));
    let row = until(&files, transfer, |t| {
        t.status == TransferStatus::Cancelled && t.leftover.is_some()
    })
    .await;
    assert!(
        row.leftover
            .as_deref()
            .unwrap()
            .contains("left on this computer"),
        "{row:?}"
    );
    assert!(fake.part.lock().unwrap().is_some(), "the part file stays");
    // The target is free, and the part file waits for a session.
    *fake.discard_error.lock().unwrap() = None;
    let _later = files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    let cleared = until(&files, transfer, |t| t.leftover.is_none()).await;
    assert_eq!(cleared.status, TransferStatus::Cancelled);
    assert_eq!(*fake.part.lock().unwrap(), None);
    // It is tried once, not on every session.
    let calls = fake.discard_calls.load(Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn a_discard_that_still_cannot_reach_the_host_waits_for_the_next_session_again() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    *fake.discard_error.lock().unwrap() = Some("closed".into());
    assert!(files.cancel(transfer));
    until(&files, transfer, |t| t.leftover.is_some()).await;
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(get(&files, transfer).leftover.is_some(), "still left");
    *fake.discard_error.lock().unwrap() = None;
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    until(&files, transfer, |t| t.leftover.is_none()).await;
}

#[tokio::test]
async fn a_discard_that_fails_for_another_reason_reports_the_cause_and_is_not_retried() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    *fake.discard_error.lock().unwrap() = Some("permission denied".into());
    assert!(files.cancel(transfer));
    let row = until(&files, transfer, |t| t.leftover.is_some()).await;
    assert!(
        row.leftover
            .as_deref()
            .unwrap()
            .contains("permission denied"),
        "{row:?}"
    );
    let calls = fake.discard_calls.load(Ordering::SeqCst);
    *fake.discard_error.lock().unwrap() = None;
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), calls, "no retry");
    assert!(get(&files, transfer).leftover.is_some());
}

#[tokio::test]
async fn a_file_transferred_again_replaces_what_a_cancel_could_not_remove() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let old = download(&files, id, "big");
    until(&files, old, |t| t.progress.done >= 1).await;
    *fake.discard_error.lock().unwrap() = Some("closed".into());
    assert!(files.cancel(old));
    until(&files, old, |t| t.leftover.is_some()).await;
    *fake.discard_error.lock().unwrap() = None;
    let newer = queue_again(&files, id, "big").await;
    until(&files, newer, |t| t.progress.done >= 50).await;
    let calls = fake.discard_calls.load(Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        fake.discard_calls.load(Ordering::SeqCst),
        calls,
        "the newer part file stays"
    );
    assert!(fake.part.lock().unwrap().is_some());
    assert_eq!(get(&files, old).leftover, None);
    files.cancel(newer);
}

#[tokio::test]
async fn cancelling_a_failed_row_leaves_the_part_file_of_a_newer_transfer_from_another_source() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    // /a/x.txt and /b/x.txt are both downloaded to /tmp/into/x.txt, and both fail.
    *fake.fail.lock().unwrap() = Some("boom".into());
    let older = files
        .download(id, "/a/x.txt", Path::new("/tmp/into"), true)
        .unwrap();
    until(&files, older, |t| t.status == TransferStatus::Failed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let newer = files
        .download(id, "/b/x.txt", Path::new("/tmp/into"), true)
        .unwrap();
    until(&files, newer, |t| t.status == TransferStatus::Failed).await;
    assert!(fake.part.lock().unwrap().is_some());
    assert!(files.cancel(older));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        fake.part.lock().unwrap().is_some(),
        "the newer part file stays"
    );
    assert!(fake.discards.lock().unwrap().is_empty());
    // Cancelling the newer one removes it.
    assert!(files.cancel(newer));
    pending(&fake, 1).await;
    assert_eq!(*fake.part.lock().unwrap(), None);
}

#[tokio::test]
async fn an_upload_discard_leaves_the_part_file_of_another_local_file() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let one = files
        .upload(id, Path::new("/tmp/a/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    until(&files, one, |t| t.status == TransferStatus::Failed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let two = files
        .upload(id, Path::new("/tmp/b/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    until(&files, two, |t| t.status == TransferStatus::Failed).await;
    assert!(files.cancel(one));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(fake.part.lock().unwrap().is_some());
    assert!(fake.discards.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_session_cut_by_a_cancel_or_an_error_is_not_handed_to_the_next_transfer() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    let fake = sftp(&connector);
    let opens = || {
        connector.made.lock().unwrap()[0]
            .sftp_opens
            .load(Ordering::SeqCst)
    };
    // A transfer that ends whole leaves its session for the next one.
    let first = download(&files, id, "a");
    until(&files, first, |t| t.status == TransferStatus::Completed).await;
    let second = download(&files, id, "b");
    until(&files, second, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(opens(), 2, "the browse session and one for both transfers");
    // One cut by a cancel is not.
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let cut = download(&files, id, "c");
    until(&files, cut, |t| t.progress.done >= 1).await;
    assert!(files.cancel(cut));
    until(&files, cut, |t| t.status == TransferStatus::Cancelled).await;
    *fake.delay.lock().unwrap() = Duration::ZERO;
    fake.size.store(0, Ordering::SeqCst);
    let before = opens();
    let next = download(&files, id, "d");
    until(&files, next, |t| t.status == TransferStatus::Completed).await;
    assert!(
        opens() > before,
        "a new session, not the cut one: {before} then {}",
        opens()
    );
    // Nor one that ended with an error.
    tokio::time::sleep(Duration::from_millis(300)).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let bad = download(&files, id, "e");
    until(&files, bad, |t| t.status == TransferStatus::Failed).await;
    let before = opens();
    let after = download(&files, id, "f");
    until(&files, after, |t| t.status == TransferStatus::Completed).await;
    assert!(opens() > before, "a new session after an error");
}

/// Cancels a running download of `name` while every discard fails as a
/// lost connection, so it waits for a session.
async fn cancelled_with_a_waiting_discard(
    files: &Files,
    fake: &FakeSftp,
    id: u64,
    name: &str,
) -> u64 {
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.discard_error.lock().unwrap() = Some("closed".into());
    let transfer = download(files, id, name);
    until(files, transfer, |t| t.progress.done >= 1).await;
    assert!(files.cancel(transfer));
    until(files, transfer, |t| t.leftover.is_some()).await;
    transfer
}

#[tokio::test]
async fn a_panic_in_a_discard_of_a_paused_item_frees_its_target() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    fake.discard_panics.store(true, Ordering::SeqCst);
    assert!(files.cancel(transfer));
    tokio::time::sleep(Duration::from_millis(50)).await;
    fake.discard_panics.store(false, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::ZERO;
    let again = queue_again(&files, id, "big").await;
    until(&files, again, |t| t.status == TransferStatus::Completed).await;
}

#[tokio::test]
async fn a_panic_in_a_retried_discard_frees_its_key_and_the_others_still_run() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    let a = cancelled_with_a_waiting_discard(&files, &fake, id, "a").await;
    let b = cancelled_with_a_waiting_discard(&files, &fake, id, "b").await;
    *fake.discard_error.lock().unwrap() = None;
    fake.discard_panics.store(true, Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    // The first retry panicked and lost its entry, but its key is free.
    assert!(get(&files, a).leftover.is_some());
    // The next entry in the same round still ran.
    assert_eq!(get(&files, b).leftover, None);
    *fake.delay.lock().unwrap() = Duration::ZERO;
    let again = queue_again(&files, id, "a").await;
    until(&files, again, |t| t.status == TransferStatus::Completed).await;
}

#[tokio::test]
async fn a_transfer_added_while_a_retry_runs_supersedes_the_entry_behind_it() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    let _a = cancelled_with_a_waiting_discard(&files, &fake, id, "a").await;
    let b = cancelled_with_a_waiting_discard(&files, &fake, id, "b").await;
    *fake.discard_error.lock().unwrap() = None;
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(200);
    let before = fake.discard_calls.load(Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    // The retry is inside the first discard: a new transfer of b arrives.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let newer = download(&files, id, "b");
    until(&files, newer, |t| t.progress.done >= 1).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let calls = fake.discard_calls.load(Ordering::SeqCst) - before;
    assert_eq!(calls, 1, "only the entry in front ran");
    assert!(
        fake.part.lock().unwrap().is_some(),
        "the newer part file stays"
    );
    assert_eq!(get(&files, b).leftover, None);
    files.cancel(newer);
}

#[tokio::test]
async fn the_note_stays_until_a_discard_succeeds_and_says_when_no_tries_are_left() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    let transfer = cancelled_with_a_waiting_discard(&files, &fake, id, "big").await;
    let first = get(&files, transfer).leftover.unwrap();
    for round in 1..=DISCARD_TRIES {
        files
            .open(&login("db", "db.internal"), prompter())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let note = get(&files, transfer).leftover.unwrap();
        if round < DISCARD_TRIES {
            assert_eq!(note, first, "still waiting after session {round}");
        }
    }
    let note = get(&files, transfer).leftover.unwrap();
    assert!(note.contains("no more tries are left"), "{note}");
    assert!(
        note.contains("until this file is transferred again"),
        "{note}"
    );
    // No more retries: a working session does not clear it.
    *fake.discard_error.lock().unwrap() = None;
    let calls = fake.discard_calls.load(Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), calls);
    assert!(get(&files, transfer).leftover.is_some());
}

#[tokio::test]
async fn a_failed_discard_note_goes_when_the_same_file_is_downloaded_again() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.discard_error.lock().unwrap() = Some("permission denied".into());
    let old = download(&files, id, "big");
    until(&files, old, |t| t.progress.done >= 1).await;
    assert!(files.cancel(old));
    let row = until(&files, old, |t| t.leftover.is_some()).await;
    assert!(row.leftover.unwrap().contains("permission denied"));
    *fake.discard_error.lock().unwrap() = None;
    let newer = queue_again(&files, id, "big").await;
    assert_eq!(get(&files, old).leftover, None);
    files.cancel(newer);
}

#[tokio::test]
async fn a_new_upload_does_not_claim_the_old_part_file_is_gone() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.discard_error.lock().unwrap() = Some("closed".into());
    let old = files
        .upload(id, Path::new("/tmp/a/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    until(&files, old, |t| t.progress.done >= 1).await;
    assert!(files.cancel(old));
    until(&files, old, |t| t.leftover.is_some()).await;
    *fake.discard_error.lock().unwrap() = None;
    // Another local file to the same remote name.
    let newer = loop {
        match files.upload(id, Path::new("/tmp/b/x"), "/srv", true, "/tmp/s".into()) {
            Err(FilesError::Busy(_)) => tokio::time::sleep(Duration::from_millis(2)).await,
            other => break other.unwrap(),
        }
    };
    let note = get(&files, old).leftover.expect("the note stays");
    assert!(note.contains("may remain on the host"), "{note}");
    // A waiting retry no longer runs for it.
    let calls = fake.discard_calls.load(Ordering::SeqCst);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), calls);
    files.cancel(newer);
}

#[tokio::test]
async fn waiting_discards_are_capped_when_pushed_again_too() {
    let (_, files) = files();
    let id = open(&files).await;
    let transfer = download(&files, id, "a");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    let mut state = files.inner.lock();
    for n in 0..MAX_QUEUED + 5 {
        let mut p = pending_for_state(&state, transfer);
        p.id = 10_000 + n as u64;
        push_pending(&mut state, p);
    }
    assert_eq!(state.pending.len(), MAX_QUEUED);
    assert_eq!(state.pending[0].id, 10_005, "the oldest went");
}

fn pending_for_state(state: &State, id: u64) -> Pending {
    let item = state.items.get(&id).expect("listed");
    Pending {
        id,
        key: format!("k{id}"),
        target: item.target.clone(),
        tries: 1,
    }
}

#[tokio::test]
async fn a_session_left_idle_again_is_not_evicted_by_its_earlier_stay() {
    let (connector, files) = files();
    let id = open(&files).await;
    let _ = id;
    let session = Arc::clone(&sftp(&connector)) as Arc<dyn SftpPort>;
    let host = login("db", "db.internal");
    keep_idle(&files.inner, &host, Arc::clone(&session));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let taken = take_idle(&files.inner, &host).expect("pooled");
    keep_idle(&files.inner, &host, taken);
    // The first stay's expiry (200 ms) passes: the second has 100 ms left.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        take_idle(&files.inner, &host).is_some(),
        "not evicted early"
    );
    keep_idle(&files.inner, &host, session);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        take_idle(&files.inner, &host).is_none(),
        "gone after its own expiry"
    );
}

#[tokio::test]
async fn cancelling_an_older_failed_download_leaves_the_newer_jobs_part_file_for_its_retry() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    // The same source to the same destination twice, and both fail.
    *fake.fail.lock().unwrap() = Some("boom".into());
    let a = files
        .download(id, "/srv/x.bin", Path::new("/tmp/into"), true)
        .unwrap();
    until(&files, a, |t| t.status == TransferStatus::Failed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let b = files
        .download(id, "/srv/x.bin", Path::new("/tmp/into"), true)
        .unwrap();
    until(&files, b, |t| t.status == TransferStatus::Failed).await;
    let part = *fake.part.lock().unwrap();
    assert!(part.is_some());
    assert!(files.cancel(a));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fake.discard_calls.load(Ordering::SeqCst),
        0,
        "no discard ran"
    );
    assert_eq!(
        *fake.part.lock().unwrap(),
        part,
        "the newer part file stays"
    );
    assert_eq!(get(&files, a).status, TransferStatus::Cancelled);
    assert_eq!(get(&files, a).leftover, None);
    files.retry(b).unwrap();
    let done = until(&files, b, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(Some(done.progress.resumed_from), part, "the retry resumed");
}

#[tokio::test]
async fn cancelling_an_older_failed_upload_leaves_the_newer_jobs_part_file_for_its_retry() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let a = files
        .upload(id, Path::new("/tmp/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    until(&files, a, |t| t.status == TransferStatus::Failed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let b = files
        .upload(id, Path::new("/tmp/x"), "/srv", true, "/tmp/s".into())
        .unwrap();
    until(&files, b, |t| t.status == TransferStatus::Failed).await;
    let part = *fake.part.lock().unwrap();
    assert!(files.cancel(a));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*fake.part.lock().unwrap(), part);
    files.retry(b).unwrap();
    let done = until(&files, b, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(Some(done.progress.resumed_from), part);
}

#[tokio::test]
async fn a_job_retried_after_a_newer_one_is_the_one_with_a_say() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let a = download(&files, id, "x");
    until(&files, a, |t| t.status == TransferStatus::Failed).await;
    *fake.fail.lock().unwrap() = Some("boom".into());
    let b = download(&files, id, "x");
    until(&files, b, |t| t.status == TransferStatus::Failed).await;
    // A takes the file again; now B is the older claim.
    *fake.fail.lock().unwrap() = Some("boom".into());
    files.retry(a).unwrap();
    until(&files, a, |t| t.status == TransferStatus::Failed).await;
    let part = *fake.part.lock().unwrap();
    assert!(files.cancel(b));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.discard_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*fake.part.lock().unwrap(), part);
    // The newest claim does remove it.
    assert!(files.cancel(a));
    pending(&fake, 1).await;
}

#[tokio::test]
async fn each_job_carries_its_own_owner_token_to_the_adapter() {
    let (connector, files) = files();
    let id = open(&files).await;
    let a = download(&files, id, "a");
    let b = files
        .upload(id, Path::new("/tmp/f"), "/srv", true, "/tmp/s".into())
        .unwrap();
    settle(&files).await;
    let fake = sftp(&connector);
    assert_eq!(
        fake.downloads.lock().unwrap()[0].owner,
        files.owner_token(a)
    );
    assert_eq!(fake.uploads.lock().unwrap()[0].owner, files.owner_token(b));
    assert_ne!(files.owner_token(a), files.owner_token(b));
    assert_eq!(files.owner_token(a) & ((1 << OWNER_ID_BITS) - 1), a);
    assert!(
        files.owner_token(a) >> OWNER_ID_BITS > 0,
        "the run is in it"
    );
}

/// Reads the row until `cleaning` turns false, asserting that the note is
/// final by then: a reader that sees the cleaning over never sees it early.
async fn watch_cleaning(files: &Files, id: u64, expect_note: bool) -> TransferState {
    let mut saw_cleaning = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = get(files, id);
            if row.cleaning {
                assert_eq!(row.status, TransferStatus::Cancelled, "{row:?}");
                saw_cleaning = true;
            } else if saw_cleaning {
                assert_eq!(row.leftover.is_some(), expect_note, "{row:?}");
                return row;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the cleaning ended")
}

#[tokio::test]
async fn a_cancelled_idle_row_is_cleaning_from_the_cancel_and_its_note_is_final_when_that_ends() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(100);
    *fake.discard_error.lock().unwrap() = Some("permission denied".into());
    assert!(files.cancel(transfer));
    // The first read after the cancel already says it is being cleaned.
    let first = get(&files, transfer);
    assert_eq!(first.status, TransferStatus::Cancelled);
    assert!(first.cleaning && first.leftover.is_none(), "{first:?}");
    let last = watch_cleaning(&files, transfer, true).await;
    assert!(last.leftover.unwrap().contains("permission denied"));
}

#[tokio::test]
async fn a_cancelled_running_row_is_cleaning_when_it_turns_cancelled() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(100);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    assert!(files.cancel(transfer));
    let row = until(&files, transfer, |t| t.status == TransferStatus::Cancelled).await;
    assert!(row.cleaning, "{row:?}");
    let last = watch_cleaning(&files, transfer, false).await;
    assert!(!last.cleaning && last.leftover.is_none());
}

#[tokio::test]
async fn a_row_is_cleaning_while_a_retried_discard_runs_and_its_note_is_final_after() {
    let (connector, files) = files();
    let id = open(&files).await;
    let fake = sftp(&connector);
    let transfer = cancelled_with_a_waiting_discard(&files, &fake, id, "big").await;
    // Waiting for a session is not cleaning: the note says what is left.
    let waiting = get(&files, transfer);
    assert!(
        !waiting.cleaning && waiting.leftover.is_some(),
        "{waiting:?}"
    );
    *fake.discard_error.lock().unwrap() = None;
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(100);
    files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    let last = watch_cleaning(&files, transfer, false).await;
    assert_eq!(last.leftover, None);
}

#[tokio::test]
async fn a_row_that_never_ran_is_never_cleaning() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let id = open(&files).await;
    *sftp(&connector).delay.lock().unwrap() = Duration::from_secs(60);
    let _running = download(&files, id, "a");
    let waiting = download(&files, id, "b");
    assert!(files.cancel(waiting));
    assert!(!get(&files, waiting).cleaning);
    files.cancel_many(&[1]);
}

/// The same host id, edited: another address.
fn edited_endpoint() -> Login {
    login("db", "db2.internal")
}

/// The same host id with another identity.
fn edited_identity() -> Login {
    let mut edited = login("db", "db.internal");
    edited.identity = Some(tauminus_domain::IdentityId::parse("work").unwrap());
    edited
}

/// Opens a browse session with `login` and finishes one download on it, so
/// its transfer session is left idle.
async fn one_download_then_idle(files: &Files, login: &Login) -> u64 {
    let id = files.open(login, prompter()).await.unwrap();
    let transfer = download(files, id, "first");
    until(files, transfer, |t| t.status == TransferStatus::Completed).await;
    id
}

fn idle_count(files: &Files) -> usize {
    files.inner.lock().idle.values().map(Vec::len).sum()
}

#[tokio::test]
async fn an_edited_endpoint_does_not_reuse_the_idle_session_of_the_old_one() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    one_download_then_idle(&files, &login("db", "db.internal")).await;
    assert_eq!(idle_count(&files), 1, "left for the next transfer");
    // The host is edited, Files is opened again, and a transfer is queued.
    let new = edited_endpoint();
    let id = files.open(&new, prompter()).await.unwrap();
    let transfer = download(&files, id, "second");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    let made = connector.made.lock().unwrap();
    assert_eq!(made.len(), 2, "a connection to the new endpoint");
    assert_eq!(
        made[0].sftp.downloads.lock().unwrap().len(),
        1,
        "only the first"
    );
    assert_eq!(
        made[1].sftp.downloads.lock().unwrap().len(),
        1,
        "the second went to the new one"
    );
    drop(made);
    // The stale idle session is gone, not waiting for the old host.
    let held = files.inner.lock();
    let stale = held
        .idle
        .values()
        .flatten()
        .any(|(_, _, opened_with)| !same_login(opened_with, &new));
    assert!(!stale);
}

#[tokio::test]
async fn an_edited_identity_does_not_reuse_the_idle_session_of_the_old_one() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    one_download_then_idle(&files, &login("db", "db.internal")).await;
    let id = files.open(&edited_identity(), prompter()).await.unwrap();
    let before = connector.made.lock().unwrap()[0]
        .sftp_opens
        .load(Ordering::SeqCst);
    let transfer = download(&files, id, "second");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    // The connection pool also keys by identity: a second connection.
    let made = connector.made.lock().unwrap();
    assert_eq!(made.len(), 2);
    assert_eq!(made[1].sftp.downloads.lock().unwrap().len(), 1);
    assert_eq!(
        made[0].sftp_opens.load(Ordering::SeqCst),
        before,
        "the old connection opened no session for it"
    );
}

#[tokio::test]
async fn an_unchanged_host_still_reuses_its_idle_session() {
    let (connector, files) = files();
    files.set_limits(limits(1));
    let same = login("db", "db.internal");
    let id = one_download_then_idle(&files, &same).await;
    let opens = || {
        connector.made.lock().unwrap()[0]
            .sftp_opens
            .load(Ordering::SeqCst)
    };
    assert_eq!(opens(), 2, "the browse session and one for the transfer");
    let transfer = download(&files, id, "second");
    until(&files, transfer, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(opens(), 2, "the idle session served it");
    // A login that is equal in every part counts as the same one.
    let second = files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    let again = download(&files, second, "third");
    until(&files, again, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(opens(), 3, "only the new browse session");
    assert_eq!(connector.made.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_refusal_of_the_old_login_does_not_fail_the_edited_one() {
    let (connector, files) = files();
    let old = files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    let new = files.open(&edited_endpoint(), prompter()).await.unwrap();
    // The old login is refused, as a dead password would be.
    refuse(&files.inner, &login("db", "db.internal"), "wrong password");
    let on_new = download(&files, new, "a");
    until(&files, on_new, |t| t.status == TransferStatus::Completed).await;
    let on_old = download(&files, old, "b");
    let failed = until(&files, on_old, |t| t.status == TransferStatus::Failed).await;
    assert_eq!(failed.cause.as_deref(), Some("wrong password"));
    assert!(connector.made.lock().unwrap().len() >= 2);
}

#[tokio::test]
async fn opening_the_edited_host_clears_the_verdict_of_its_old_login() {
    let (_, files) = files();
    let old = files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    refuse(&files.inner, &login("db", "db.internal"), "wrong password");
    let failed = download(&files, old, "x");
    until(&files, failed, |t| t.status == TransferStatus::Failed).await;
    // The user edits the host and opens Files again: the old verdict goes.
    files.open(&edited_endpoint(), prompter()).await.unwrap();
    assert!(files.inner.lock().refused.is_empty());
    files.retry(failed).unwrap();
    until(&files, failed, |t| t.status == TransferStatus::Completed).await;
}

#[tokio::test]
async fn a_discard_never_goes_through_a_browse_session_of_another_login() {
    let (connector, files) = files();
    let old_login = login("db", "db.internal");
    let id = files.open(&old_login, prompter()).await.unwrap();
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    // The old session is closed and the host is edited: only a session of
    // the new login is open now.
    files.close(id);
    let _new = files.open(&edited_endpoint(), prompter()).await.unwrap();
    connector.made.lock().unwrap()[0].drop_link();
    let before = connector.made.lock().unwrap()[1]
        .sftp
        .discard_calls
        .load(Ordering::SeqCst);
    assert!(files.cancel(transfer));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let after = connector.made.lock().unwrap()[1]
        .sftp
        .discard_calls
        .load(Ordering::SeqCst);
    assert_eq!(
        after, before,
        "the new server was not asked to remove the old one's file"
    );
}

#[tokio::test]
async fn a_copy_matches_each_side_to_its_own_login_after_an_edited_source_and_destination() {
    use crate::fakes::FakeFile;
    let (connector, files) = files();
    files.set_limits(limits(1));
    let put = |n: usize, data: u8| {
        connector.made.lock().unwrap()[n]
            .sftp
            .store
            .files
            .lock()
            .unwrap()
            .insert(
                "/srv/a.bin".into(),
                FakeFile {
                    data: vec![data; 4000],
                    modified: Some(5),
                    mode: Some(0o644),
                },
            );
    };
    let source = files
        .open(&login("db", "db.internal"), prompter())
        .await
        .unwrap();
    let dest = files
        .open(&login("web", "web.internal"), prompter())
        .await
        .unwrap();
    put(0, 1);
    let first = files
        .copy(source, "/srv/a.bin", dest, "/out", true, "/tmp/s".into())
        .unwrap();
    until(&files, first, |t| t.status == TransferStatus::Completed).await;
    let made = |n: usize| Arc::clone(&connector.made.lock().unwrap()[n]);
    assert_eq!(
        made(1).sftp.store.files.lock().unwrap()["/out/a.bin"].data[0],
        1
    );
    let dest_opens = made(1).sftp_opens.load(Ordering::SeqCst);
    // The source host is edited to another address: the copy reads from it,
    // not from the old one, and the destination's idle session is reused.
    let edited_source = files.open(&edited_endpoint(), prompter()).await.unwrap();
    assert_eq!(connector.made.lock().unwrap().len(), 3);
    put(2, 2);
    let second = files
        .copy(
            edited_source,
            "/srv/a.bin",
            dest,
            "/out",
            true,
            "/tmp/s".into(),
        )
        .unwrap();
    until(&files, second, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(
        made(1).sftp.store.files.lock().unwrap()["/out/a.bin"].data[0],
        2
    );
    assert!(
        !made(2).sftp.store.reads.lock().unwrap().is_empty(),
        "read from the edited host"
    );
    assert_eq!(
        made(1).sftp_opens.load(Ordering::SeqCst),
        dest_opens,
        "the destination's idle session served the second copy"
    );
    // The destination gets another identity: the copy writes there, and
    // the old destination's idle session is not used.
    let mut edited_dest = login("web", "web.internal");
    edited_dest.identity = Some(tauminus_domain::IdentityId::parse("work").unwrap());
    let new_dest = files.open(&edited_dest, prompter()).await.unwrap();
    assert_eq!(connector.made.lock().unwrap().len(), 4);
    let before = made(1).sftp_opens.load(Ordering::SeqCst);
    let third = files
        .copy(
            edited_source,
            "/srv/a.bin",
            new_dest,
            "/out",
            true,
            "/tmp/s".into(),
        )
        .unwrap();
    until(&files, third, |t| t.status == TransferStatus::Completed).await;
    assert_eq!(
        made(3).sftp.store.files.lock().unwrap()["/out/a.bin"].data[0],
        2
    );
    assert_eq!(
        made(1).sftp_opens.load(Ordering::SeqCst),
        before,
        "the old destination was left alone"
    );
}

#[tokio::test]
async fn with_no_history_kept_a_completed_row_stays_until_the_view_acknowledges_it() {
    let (_, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let transfer = download(&files, id, "a");
    tokio::time::sleep(Duration::from_millis(100)).await;
    // A reader that closed before handling the result leaves it for the next.
    let first = files.transfers();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, transfer);
    assert_eq!(first[0].status, TransferStatus::Completed);
    let second = files.transfers();
    assert_eq!(second, first, "a read alone gives it away");
    let revision = first[0].revision;
    // An acknowledgement for another id, an unknown one, or another revision
    // changes nothing.
    files.acknowledge(&[(transfer + 100, revision), (0, 0), (transfer, revision + 1)]);
    assert_eq!(files.transfers().len(), 1);
    // The live view handled it: the setting applies.
    files.acknowledge(&[(transfer, revision), (transfer, revision)]);
    assert_eq!(files.transfers(), Vec::new());
    files.acknowledge(&[(transfer, revision)]);
}

#[tokio::test]
async fn a_row_that_finishes_between_reads_is_not_pruned_by_another_finish() {
    let (_, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let a = download(&files, id, "a");
    tokio::time::sleep(Duration::from_millis(50)).await;
    // No read yet. Another transfer finishes and prunes.
    let b = download(&files, id, "b");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ids: Vec<u64> = files.transfers().iter().map(|t| t.id).collect();
    assert_eq!(ids, vec![a, b]);
}

#[tokio::test]
async fn a_failed_row_keeps_its_cause_and_retry_through_polls_with_no_history_kept() {
    let (connector, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.status == TransferStatus::Failed).await;
    for _ in 0..5 {
        let rows = files.transfers();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].cause.as_deref().unwrap().contains("boom"));
        assert!(matches!(rows[0].resume, Some(Start::Resume { .. })));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    files.retry(transfer).unwrap();
    // Wait without reading, so the outcome is first delivered below.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rows = files.transfers();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, TransferStatus::Completed);
    assert_eq!(files.transfers().len(), 1, "still there until acknowledged");
    files.acknowledge(&[(transfer, rows[0].revision)]);
    assert_eq!(files.transfers(), Vec::new());
}

#[tokio::test]
async fn failed_rows_are_capped_so_the_list_cannot_grow_without_bound() {
    let (connector, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    files.set_limits(TransferLimits {
        concurrent: 8,
        history_keep: 0,
    });
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.drops.store(usize::MAX / 2, Ordering::SeqCst);
    // Every transfer fails fast as its connection keeps dropping.
    for round in 0..(MAX_QUEUED + 20) {
        let transfer = loop {
            match files.download(id, &format!("/srv/f{round}"), Path::new("/tmp/into"), true) {
                Err(FilesError::TooManyTransfers) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => break other.unwrap(),
            }
        };
        let _ = transfer;
        if round % 100 == 99 {
            settle(&files).await;
        }
    }
    settle(&files).await;
    let rows = files.transfers();
    assert!(rows.len() <= MAX_QUEUED, "{} rows", rows.len());
    assert!(rows.iter().all(|t| t.status == TransferStatus::Failed));
}

#[tokio::test]
async fn an_acknowledgement_for_a_row_still_being_cleaned_does_nothing() {
    let (connector, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(1000, Ordering::SeqCst);
    *fake.delay.lock().unwrap() = Duration::from_secs(60);
    let transfer = download(&files, id, "big");
    until(&files, transfer, |t| t.progress.done >= 1).await;
    files.pause(transfer).unwrap();
    until(&files, transfer, |t| t.status == TransferStatus::Paused).await;
    *fake.discard_delay.lock().unwrap() = Duration::from_millis(150);
    *fake.discard_error.lock().unwrap() = Some("permission denied".into());
    assert!(files.cancel(transfer));
    let cleaning = get(&files, transfer);
    assert!(cleaning.cleaning && cleaning.status == TransferStatus::Cancelled);
    // The view acknowledges the Cancelled row it applied, while it is cleaned.
    files.acknowledge(&[(transfer, cleaning.revision)]);
    // The warning is published: the row is the final one, and was not pruned.
    let done = until(&files, transfer, |t| t.leftover.is_some() && !t.cleaning).await;
    assert!(done.leftover.unwrap().contains("permission denied"));
    // The stale acknowledgement arriving now names an older revision.
    files.acknowledge(&[(transfer, cleaning.revision)]);
    let after = get(&files, transfer);
    assert!(after.leftover.is_some(), "still there to be read");
    assert_ne!(after.revision, cleaning.revision);
    // The acknowledgement of the final revision prunes it.
    files.acknowledge(&[(transfer, after.revision)]);
    assert_eq!(files.transfers(), Vec::new());
}

#[tokio::test]
async fn a_row_that_changes_after_it_was_read_cannot_be_pruned_by_the_old_read() {
    let (connector, files) = files();
    files.set_limits(TransferLimits {
        history_keep: 0,
        ..TransferLimits::default()
    });
    let id = open(&files).await;
    let fake = sftp(&connector);
    fake.size.store(40, Ordering::SeqCst);
    *fake.fail.lock().unwrap() = Some("boom".into());
    let transfer = download(&files, id, "big");
    let failed = until(&files, transfer, |t| t.status == TransferStatus::Failed).await;
    // Retried and completed since the view read the failure.
    files.retry(transfer).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    files.acknowledge(&[(transfer, failed.revision)]);
    let rows = files.transfers();
    assert_eq!(rows.len(), 1, "the new outcome is still unread");
    assert_eq!(rows[0].status, TransferStatus::Completed);
}

#[test]
fn a_login_fingerprint_changes_with_the_endpoint_and_the_identity_only() {
    let same = login_fingerprint(&login("db", "db.internal"));
    assert_eq!(same, login_fingerprint(&login("db", "db.internal")));
    assert_ne!(same, login_fingerprint(&edited_endpoint()));
    assert_ne!(same, login_fingerprint(&edited_identity()));
    assert_eq!(same.len(), 32);
}

#[tokio::test]
async fn a_copy_hands_the_fingerprints_of_both_logins_to_the_adapter() {
    use crate::fakes::FakeFile;
    let (connector, files) = files();
    connector.seeded.lock().unwrap().insert(
        "/srv/a.bin".into(),
        FakeFile {
            data: vec![1; 100],
            modified: Some(1),
            mode: Some(0o644),
        },
    );
    let source = files.open(&edited_endpoint(), prompter()).await.unwrap();
    let dest = files.open(&edited_identity(), prompter()).await.unwrap();
    files
        .copy(source, "/srv/a.bin", dest, "/out", true, "/tmp/s".into())
        .unwrap();
    let states = settle(&files).await;
    let made = connector.made.lock().unwrap();
    let job = made
        .iter()
        .find_map(|c| c.sftp.store.opened.lock().unwrap().first().cloned())
        .unwrap_or_else(|| panic!("the destination was opened: {states:?}"));
    assert_eq!(job.from_login, login_fingerprint(&edited_endpoint()));
    assert_eq!(job.to_login, login_fingerprint(&edited_identity()));
}

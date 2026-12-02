// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tauminus_domain::tail_start;
use tokio::sync::watch;

use super::*;
use crate::fakes::{FakeFile, FakeSftp};

const MIB: usize = 1024 * 1024;

/// Bytes no two blocks of which are alike, so a block in the wrong place
/// changes the result.
fn pattern(size: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(size);
    out
}

fn job(from: &str, to: &str) -> HostCopy {
    HostCopy {
        from: from.into(),
        from_host: "db".into(),
        to: to.into(),
        to_host: "web".into(),
        from_login: String::new(),
        to_login: String::new(),
        overwrite: true,
        state: "/state".into(),
        resume: true,
        owner: 0,
    }
}

struct World {
    src: FakeSftp,
    dst: FakeSftp,
}

fn world(data: Vec<u8>, modified: Option<u64>, mode: Option<u32>) -> World {
    let (src, dst) = (FakeSftp::default(), FakeSftp::default());
    // One meter for both, so the bytes in memory between them are counted.
    *dst.store.meter.lock().unwrap() = Arc::clone(&src.store.meter.lock().unwrap());
    src.store.files.lock().unwrap().insert(
        "/srv/a.bin".into(),
        FakeFile {
            data,
            modified,
            mode,
        },
    );
    World { src, dst }
}

fn never() -> watch::Receiver<()> {
    let (stop, receiver) = watch::channel(());
    std::mem::forget(stop);
    receiver
}

fn channel() -> (
    watch::Sender<TransferProgress>,
    watch::Receiver<TransferProgress>,
) {
    watch::channel(TransferProgress::default())
}

async fn run(w: &World, copy_job: &HostCopy) -> Result<u64, SftpError> {
    copy(&w.src, &w.dst, copy_job, channel().0, never()).await
}

fn stored(w: &World, path: &str) -> FakeFile {
    w.dst
        .store
        .files
        .lock()
        .unwrap()
        .get(path)
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn the_bytes_between_reader_and_writer_never_exceed_8_mib() {
    let size = 48 * MIB;
    let w = world(pattern(size), Some(1_700_000_000), Some(0o644));
    // Big requests and a writer that is slow: an unbounded reader would
    // have the whole file in memory long before the writer is done.
    w.src.store.chunk.store(256 * 1024, Ordering::SeqCst);
    w.dst.store.chunk.store(256 * 1024, Ordering::SeqCst);
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(3);
    let moved = run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    assert_eq!(moved, size as u64);
    let meter = Arc::clone(&w.src.store.meter.lock().unwrap());
    let peak = meter.peak.load(Ordering::SeqCst);
    assert!(peak <= BUDGET, "{peak} bytes in memory at once");
    assert!(
        peak >= BUDGET / 2,
        "the pipeline fills its budget, so the bound is the budget's: {peak}"
    );
    assert_eq!(meter.held.load(Ordering::SeqCst), 0, "nothing is left held");
    assert_eq!(
        w.dst.store.checkpoints.load(Ordering::SeqCst),
        1,
        "the prefix is saved every 32 MiB"
    );
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
    assert!(w.dst.store.parts.lock().unwrap().is_empty());
    assert_eq!(w.src.store.closed_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mtime_and_mode_arrive_and_a_0600_file_stays_0600() {
    let w = world(pattern(300_000), Some(1_650_000_123), Some(0o600));
    run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    let file = stored(&w, "/out/a.bin");
    assert_eq!(file.mode, Some(0o600));
    assert_eq!(file.modified, Some(1_650_000_123));
    let (_, meta) = w.dst.store.finished.lock().unwrap()[0].clone();
    assert_eq!(meta.mode, Some(0o600));
}

#[tokio::test]
async fn a_replaced_file_keeps_the_narrower_mode_and_no_special_bits() {
    let w = world(pattern(1000), Some(5), Some(0o4755));
    w.dst.store.files.lock().unwrap().insert(
        "/out/a.bin".into(),
        FakeFile {
            data: b"old".to_vec(),
            modified: Some(1),
            mode: Some(0o640),
        },
    );
    run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    assert_eq!(stored(&w, "/out/a.bin").mode, Some(0o640), "never widened");
    let fresh = world(pattern(1000), Some(5), Some(0o4755));
    run(&fresh, &job("/srv/a.bin", "/out/b.bin")).await.unwrap();
    assert_eq!(stored(&fresh, "/out/b.bin").mode, Some(0o755));
}

#[tokio::test]
async fn nothing_replaces_an_existing_file_unless_asked() {
    let w = world(pattern(10), Some(5), Some(0o644));
    w.dst.store.files.lock().unwrap().insert(
        "/out/a.bin".into(),
        FakeFile {
            data: b"mine".to_vec(),
            ..FakeFile::default()
        },
    );
    let mut refusing = job("/srv/a.bin", "/out/a.bin");
    refusing.overwrite = false;
    let result = run(&w, &refusing).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    assert_eq!(stored(&w, "/out/a.bin").data, b"mine");
    assert_eq!(w.src.store.closed_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_interrupted_copy_resumes_from_the_destination_part_file() {
    let size = 6 * MIB;
    let w = world(pattern(size), Some(42), Some(0o644));
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    // The connection drops once 2 MiB are in place.
    *w.dst.store.cut_at.lock().unwrap() = Some(2 * MIB as u64);
    let first = run(&w, &copy_job).await;
    assert!(matches!(first, Err(SftpError::Closed)), "{first:?}");
    assert!(
        !w.dst.store.files.lock().unwrap().contains_key("/out/a.bin"),
        "not in place until whole"
    );
    let acked = w.dst.store.parts.lock().unwrap()["/out/a.bin"].acked;
    assert!(acked > 0 && acked < size as u64, "{acked}");
    w.src.store.reads.lock().unwrap().clear();
    let (tx, rx) = channel();
    let moved = copy(&w.src, &w.dst, &copy_job, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, acked);
    assert_eq!(moved, size as u64 - acked, "only the rest moved");
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
    let reads = w.src.store.reads.lock().unwrap().clone();
    let floor = tail_start(acked);
    assert!(
        reads.iter().all(|(at, _)| *at >= floor),
        "nothing before the tail check was read again"
    );
    assert_eq!(w.dst.store.restarts.load(Ordering::SeqCst), 0);
}

/// What the writer was fed, joined, and whether it came in one run of
/// offsets from `start`.
fn fed_from(w: &World, start: u64) -> Option<Vec<u8>> {
    let fed = w.dst.store.fed.lock().unwrap();
    let mut out = Vec::new();
    let mut at = start;
    for (offset, data) in fed.iter() {
        if *offset != at {
            return None;
        }
        at += data.len() as u64;
        out.extend_from_slice(data);
    }
    Some(out)
}

#[tokio::test]
async fn the_writer_is_fed_every_byte_in_order_before_it_is_written() {
    let size = 5 * MIB + 3;
    let w = world(pattern(size), Some(42), Some(0o644));
    // Slow writes keep many in flight, so they may finish in any order.
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(1);
    run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    assert_eq!(fed_from(&w, 0).as_deref(), Some(&pattern(size)[..]));
}

#[tokio::test]
async fn a_resumed_copy_feeds_only_the_rest_and_a_restart_feeds_from_zero() {
    let size = 3 * MIB;
    let w = world(pattern(size), Some(42), Some(0o644));
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(&w, &copy_job).await;
    let acked = w.dst.store.parts.lock().unwrap()["/out/a.bin"].acked;
    w.dst.store.fed.lock().unwrap().clear();
    run(&w, &copy_job).await.unwrap();
    let start = usize::try_from(acked).unwrap();
    assert_eq!(
        fed_from(&w, acked).as_deref(),
        Some(&pattern(size)[start..])
    );

    let w = world(pattern(size), Some(42), Some(0o644));
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(&w, &copy_job).await;
    {
        let mut parts = w.dst.store.parts.lock().unwrap();
        let part = parts.get_mut("/out/a.bin").unwrap();
        let end = usize::try_from(part.acked).unwrap();
        part.data[end - 10] ^= 0xff;
    }
    w.dst.store.fed.lock().unwrap().clear();
    run(&w, &copy_job).await.unwrap();
    assert_eq!(w.dst.store.restarts.load(Ordering::SeqCst), 1);
    assert_eq!(fed_from(&w, 0).as_deref(), Some(&pattern(size)[..]));
}

#[tokio::test]
async fn a_part_file_that_does_not_match_the_source_starts_over() {
    let size = 3 * MIB;
    let w = world(pattern(size), Some(42), Some(0o644));
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(&w, &copy_job).await;
    // Someone changed the bytes before the resume point.
    {
        let mut parts = w.dst.store.parts.lock().unwrap();
        let part = parts.get_mut("/out/a.bin").unwrap();
        let end = usize::try_from(part.acked).unwrap();
        part.data[end - 10] ^= 0xff;
    }
    let (tx, rx) = channel();
    let moved = copy(&w.src, &w.dst, &copy_job, tx, never()).await.unwrap();
    assert_eq!(w.dst.store.restarts.load(Ordering::SeqCst), 1);
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(moved, size as u64);
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
}

#[tokio::test]
async fn a_source_that_changed_during_the_copy_is_not_a_complete_copy() {
    let w = world(pattern(2 * MIB), Some(42), Some(0o644));
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(100);
    let touch = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        w.src
            .store
            .files
            .lock()
            .unwrap()
            .get_mut("/srv/a.bin")
            .unwrap()
            .modified = Some(43);
    };
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    let (result, ()) = tokio::join!(run(&w, &copy_job), touch);
    assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
    assert!(!w.dst.store.files.lock().unwrap().contains_key("/out/a.bin"));
}

#[tokio::test]
async fn a_cancel_stops_it_and_leaves_the_part_file_for_a_resume() {
    let w = world(pattern(8 * MIB), Some(42), Some(0o644));
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(50);
    let (stop, cancel) = watch::channel(());
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(stop);
    };
    let (result, ()) = tokio::join!(
        copy(&w.src, &w.dst, &copy_job, channel().0, cancel),
        stopper
    );
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(w.dst.store.parts.lock().unwrap().contains_key("/out/a.bin"));
    assert_eq!(w.src.store.closed_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_empty_file_and_one_that_is_not_a_chunk_multiple_copy_whole() {
    for size in [0, 1, 65_536, 65_537, 3 * 65_536 - 1] {
        let w = world(pattern(size), Some(7), Some(0o644));
        let moved = run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
        assert_eq!(moved, size as u64);
        assert_eq!(stored(&w, "/out/a.bin").data, pattern(size), "{size}");
    }
}

#[tokio::test]
async fn a_source_without_a_time_never_resumes() {
    let size = 3 * MIB;
    let w = world(pattern(size), None, Some(0o644));
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(&w, &copy_job).await;
    let (tx, rx) = channel();
    copy(&w.src, &w.dst, &copy_job, tx, never()).await.unwrap();
    assert_eq!(
        rx.borrow().resumed_from,
        0,
        "a changed file cannot be told apart"
    );
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
}

/// Aborted tasks drop their permits at their next poll, a moment after the
/// copy returned.
async fn all_back(budget: &Semaphore) {
    for _ in 0..200 {
        if budget.available_permits() == BUDGET {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(budget.available_permits(), BUDGET);
}

fn budget() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(BUDGET))
}

#[tokio::test]
async fn a_chunk_over_the_budget_is_cut_to_it_and_the_copy_is_whole() {
    let size = 20 * MIB;
    let w = world(pattern(size), Some(9), Some(0o644));
    w.src.store.chunk.store(16 * MIB, Ordering::SeqCst);
    w.dst.store.chunk.store(16 * MIB, Ordering::SeqCst);
    let moved = run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    assert_eq!(moved, size as u64);
    let meter = Arc::clone(&w.src.store.meter.lock().unwrap());
    assert!(meter.peak.load(Ordering::SeqCst) <= BUDGET);
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
}

#[tokio::test]
async fn a_chunk_that_does_not_divide_the_budget_still_stays_within_it() {
    let size = 30_000_000;
    let w = world(pattern(size), Some(9), Some(0o644));
    w.src.store.chunk.store(100_003, Ordering::SeqCst);
    w.dst.store.chunk.store(100_003, Ordering::SeqCst);
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(2);
    run(&w, &job("/srv/a.bin", "/out/a.bin")).await.unwrap();
    let meter = Arc::clone(&w.src.store.meter.lock().unwrap());
    let peak = meter.peak.load(Ordering::SeqCst);
    assert!(peak <= BUDGET, "{peak}");
    assert!(peak > BUDGET - 2 * 100_003, "the budget is used: {peak}");
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
}

#[tokio::test]
async fn every_byte_of_the_budget_comes_back_after_a_cancel_and_after_an_error() {
    // Cancelled while reads and writes are in flight.
    let w = world(pattern(24 * MIB), Some(9), Some(0o644));
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(40);
    let held = budget();
    let (stop, cancel) = watch::channel(());
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(stop);
    };
    let (result, ()) = tokio::join!(
        copy_within(
            &w.src,
            &w.dst,
            &copy_job,
            channel().0,
            cancel,
            Arc::clone(&held)
        ),
        stopper
    );
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    all_back(&held).await;
    // A write that fails.
    let w = world(pattern(24 * MIB), Some(9), Some(0o644));
    *w.dst.store.cut_at.lock().unwrap() = Some(4 * MIB as u64);
    let held = budget();
    let result = copy_within(
        &w.src,
        &w.dst,
        &copy_job,
        channel().0,
        never(),
        Arc::clone(&held),
    )
    .await;
    assert!(matches!(result, Err(SftpError::Closed)), "{result:?}");
    all_back(&held).await;
}

#[tokio::test]
async fn a_target_that_appears_during_a_copy_fails_it_and_leaves_no_record() {
    let w = world(pattern(2 * MIB), Some(9), Some(0o644));
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(30);
    let mut refusing = job("/srv/a.bin", "/out/a.bin");
    refusing.overwrite = false;
    let appear = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        w.dst.store.files.lock().unwrap().insert(
            "/out/a.bin".into(),
            FakeFile {
                data: b"theirs".to_vec(),
                ..FakeFile::default()
            },
        );
    };
    let (result, ()) = tokio::join!(run(&w, &refusing), appear);
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    assert_eq!(stored(&w, "/out/a.bin").data, b"theirs");
    assert!(w.dst.store.parts.lock().unwrap().is_empty());
    assert!(
        w.dst.store.records.lock().unwrap().is_empty(),
        "no record is saved after the part file went"
    );
}

#[tokio::test]
async fn a_cancel_during_finish_is_seen_after_it_with_the_file_in_place() {
    let w = world(pattern(MIB), Some(9), Some(0o600));
    *w.dst.store.finish_delay.lock().unwrap() = Duration::from_millis(150);
    let (stop, cancel) = watch::channel(());
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(stop);
    };
    let (result, ()) = tokio::join!(
        copy(&w.src, &w.dst, &copy_job, channel().0, cancel),
        stopper
    );
    assert_eq!(result.unwrap(), MIB as u64, "complete, not half cancelled");
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(MIB));
    assert!(w.dst.store.parts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_source_that_grew_during_the_copy_is_not_a_complete_copy() {
    let w = world(pattern(2 * MIB), Some(42), Some(0o644));
    *w.dst.store.write_delay.lock().unwrap() = Duration::from_millis(100);
    let grow = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        w.src
            .store
            .files
            .lock()
            .unwrap()
            .get_mut("/srv/a.bin")
            .unwrap()
            .data
            .push(1);
    };
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    let (result, ()) = tokio::join!(run(&w, &copy_job), grow);
    assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
    assert!(!w.dst.store.files.lock().unwrap().contains_key("/out/a.bin"));
}

#[tokio::test]
async fn an_open_file_that_changed_is_found_by_its_handle_when_its_path_looks_the_same() {
    let w = world(pattern(MIB), Some(42), Some(0o644));
    // The path still says 42; the open file says it was written since.
    *w.src.store.fstat_modified.lock().unwrap() = Some(43);
    let result = run(&w, &job("/srv/a.bin", "/out/a.bin")).await;
    assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
    assert!(!w.dst.store.files.lock().unwrap().contains_key("/out/a.bin"));
}

fn one_host(job: &mut HostCopy) {
    job.to_host = job.from_host.clone();
}

#[tokio::test]
async fn a_copy_that_cannot_check_it_is_not_onto_itself_fails_when_it_would_replace() {
    let w = world(pattern(1000), Some(7), Some(0o644));
    w.src.store.canon_fails.store(true, Ordering::SeqCst);
    let mut replacing = job("/srv/a.bin", "/out/a.bin");
    one_host(&mut replacing);
    let result = run(&w, &replacing).await;
    let Err(SftpError::Server(why)) = &result else {
        panic!("{result:?}");
    };
    assert!(why.contains("no realpath"), "{why}");
    assert!(why.contains("without replacing"), "{why}");
    assert!(w.src.store.reads.lock().unwrap().is_empty());
    // Without replacing, an existing target is refused on its own.
    let mut keeping = replacing.clone();
    keeping.overwrite = false;
    run(&w, &keeping).await.unwrap();
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(1000));
}

#[tokio::test]
async fn a_cancel_does_not_wait_for_the_server_to_resolve_the_paths() {
    let w = world(pattern(1000), Some(7), Some(0o644));
    w.src.store.canon_stalls.store(true, Ordering::SeqCst);
    let mut same_host = job("/srv/a.bin", "/out/a.bin");
    one_host(&mut same_host);
    let (stop, cancel) = watch::channel(());
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(stop);
    };
    let (result, ()) = tokio::join!(
        copy(&w.src, &w.dst, &same_host, channel().0, cancel),
        stopper
    );
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(w.src.store.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_source_that_reports_no_size_is_refused_before_the_destination_is_opened() {
    let w = world(pattern(1000), Some(7), Some(0o644));
    w.src.store.no_size.store(true, Ordering::SeqCst);
    let result = run(&w, &job("/srv/a.bin", "/out/a.bin")).await;
    let Err(SftpError::Server(why)) = &result else {
        panic!("{result:?}");
    };
    assert!(why.contains("does not report the file size"), "{why}");
    assert!(
        w.dst.store.opened.lock().unwrap().is_empty(),
        "nothing opened"
    );
    assert!(w.dst.store.parts.lock().unwrap().is_empty());
    assert!(w.dst.store.files.lock().unwrap().is_empty());
}

/// Runs `copy` and drops its cancel sender after `after`; returns how long
/// the copy took to end and what it said.
async fn cancelled_after(
    w: &World,
    copy_job: &HostCopy,
    after: Duration,
) -> (Duration, Result<u64, SftpError>) {
    let (stop, cancel) = watch::channel(());
    let started = tokio::time::Instant::now();
    let stopper = async {
        tokio::time::sleep(after).await;
        drop(stop);
    };
    let (result, ()) = tokio::join!(copy(&w.src, &w.dst, copy_job, channel().0, cancel), stopper);
    (started.elapsed(), result)
}

/// A copy cut at 1 MiB, so a resumable part file waits on the destination.
async fn with_resumable_part(size: usize) -> (World, HostCopy) {
    let w = world(pattern(size), Some(9), Some(0o644));
    let copy_job = job("/srv/a.bin", "/out/a.bin");
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(&w, &copy_job).await;
    assert!(w.dst.store.parts.lock().unwrap()["/out/a.bin"].acked > 0);
    w.src.store.closed_reads.store(0, Ordering::SeqCst);
    (w, copy_job)
}

#[tokio::test]
async fn a_cancel_while_the_source_is_being_opened_ends_the_copy_at_once() {
    let w = world(pattern(MIB), Some(9), Some(0o644));
    w.src.store.stall_open_read.store(true, Ordering::SeqCst);
    let (took, result) = cancelled_after(
        &w,
        &job("/srv/a.bin", "/out/a.bin"),
        Duration::from_millis(30),
    )
    .await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(
        w.dst.store.opened.lock().unwrap().is_empty(),
        "the destination was never opened"
    );
    assert!(w.dst.store.parts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_cancel_while_the_destination_is_being_opened_leaves_no_part_file() {
    let w = world(pattern(MIB), Some(9), Some(0o644));
    w.dst.store.stall_open_write.store(true, Ordering::SeqCst);
    let (took, result) = cancelled_after(
        &w,
        &job("/srv/a.bin", "/out/a.bin"),
        Duration::from_millis(30),
    )
    .await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(
        w.dst.store.parts.lock().unwrap().is_empty(),
        "no new part file"
    );
    // The reader is closed, in the background.
    for _ in 0..100 {
        if w.src.store.closed_reads.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(w.src.store.closed_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_resumable_part_file_survives_a_cancel_while_the_destination_is_being_opened() {
    let (w, copy_job) = with_resumable_part(3 * MIB).await;
    w.dst.store.stall_open_write.store(true, Ordering::SeqCst);
    let (took, result) = cancelled_after(&w, &copy_job, Duration::from_millis(30)).await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(
        w.dst.store.parts.lock().unwrap().contains_key("/out/a.bin"),
        "the part file that existed before is kept"
    );
}

#[tokio::test]
async fn a_cancel_during_the_tail_check_keeps_the_resumable_part_file() {
    let (w, copy_job) = with_resumable_part(3 * MIB).await;
    // The tail check reads the source: it never answers.
    w.src.store.stall_read.store(true, Ordering::SeqCst);
    let (took, result) = cancelled_after(&w, &copy_job, Duration::from_millis(30)).await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(w.dst.store.parts.lock().unwrap().contains_key("/out/a.bin"));
    assert_eq!(
        w.src.store.closed_reads.load(Ordering::SeqCst),
        1,
        "handles closed"
    );
}

#[tokio::test]
async fn a_lost_link_during_the_same_file_check_is_closed_not_a_refusal() {
    let w = world(pattern(1000), Some(7), Some(0o644));
    w.src.store.canon_lost.store(1, Ordering::SeqCst);
    let mut replacing = job("/srv/a.bin", "/out/a.bin");
    one_host(&mut replacing);
    let result = run(&w, &replacing).await;
    assert!(matches!(result, Err(SftpError::Closed)), "{result:?}");
    assert!(w.src.store.reads.lock().unwrap().is_empty());
    // The second try goes through.
    run(&w, &replacing).await.unwrap();
}

#[tokio::test]
async fn a_symlink_source_replaced_through_another_name_of_its_folder_is_refused() {
    let w = world(pattern(1000), Some(7), Some(0o644));
    // /d/link is a link to /data/real; /alias is another name for /d.
    {
        let mut resolves = w.src.store.resolves.lock().unwrap();
        resolves.insert("/d/link".into(), "/data/real".into());
        resolves.insert("/d".into(), "/d".into());
        resolves.insert("/alias".into(), "/d".into());
    }
    {
        let mut resolves = w.dst.store.resolves.lock().unwrap();
        resolves.insert("/alias".into(), "/d".into());
    }
    let mut replacing = job("/d/link", "/alias/link");
    one_host(&mut replacing);
    w.src.store.files.lock().unwrap().insert(
        "/d/link".into(),
        FakeFile {
            data: pattern(1000),
            modified: Some(7),
            mode: Some(0o644),
        },
    );
    let result = run(&w, &replacing).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    assert!(
        w.dst.store.files.lock().unwrap().is_empty(),
        "nothing was written"
    );
}

/// A copy made with `from_login` and `to_login` cut at 1 MiB, leaving a
/// part file on the destination.
async fn cut_with(w: &World, from_login: &str, to_login: &str) -> HostCopy {
    let mut copy_job = job("/srv/a.bin", "/out/a.bin");
    copy_job.from_login = from_login.into();
    copy_job.to_login = to_login.into();
    *w.dst.store.cut_at.lock().unwrap() = Some(MIB as u64);
    let _ = run(w, &copy_job).await;
    assert!(w.dst.store.parts.lock().unwrap()["/out/a.bin"].acked > 0);
    copy_job
}

#[tokio::test]
async fn a_copy_continues_a_part_file_only_when_both_logins_are_the_same() {
    let size = 4 * MIB;
    // The same logins: it continues.
    let w = world(pattern(size), Some(9), Some(0o644));
    let same = cut_with(&w, "source-a", "dest-a").await;
    let (tx, rx) = channel();
    copy(&w.src, &w.dst, &same, tx, never()).await.unwrap();
    assert!(rx.borrow().resumed_from > 0);
    // The source host was repointed elsewhere: it starts over, and the
    // part file of the other server is gone, one new one in its place.
    let w = world(pattern(size), Some(9), Some(0o644));
    cut_with(&w, "source-a", "dest-a").await;
    let mut edited = job("/srv/a.bin", "/out/a.bin");
    edited.from_login = "source-b".into();
    edited.to_login = "dest-a".into();
    let (tx, rx) = channel();
    let moved = copy(&w.src, &w.dst, &edited, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(moved, size as u64);
    assert_eq!(stored(&w, "/out/a.bin").data, pattern(size));
    // The destination's identity changed: the same.
    let w = world(pattern(size), Some(9), Some(0o644));
    cut_with(&w, "source-a", "dest-a").await;
    let mut edited = job("/srv/a.bin", "/out/a.bin");
    edited.from_login = "source-a".into();
    edited.to_login = "dest-b".into();
    let (tx, rx) = channel();
    copy(&w.src, &w.dst, &edited, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
}

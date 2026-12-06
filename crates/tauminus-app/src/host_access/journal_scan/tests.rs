// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, watch};

use crate::ports::{
    BoxFuture, Download, HostCopy, RemoteEntry, RemoteWrite, TransferJob, TransferProgress, Upload,
};

use super::*;

const DIRECTORY: &str = "/home/journal-user/.local/state/tauminus/agents";
const PATH: &str = "/home/journal-user/.local/state/tauminus/agents/events.jsonl";
const HEADER: &[u8] = b"{\"generation\":7,\"created_ms\":1000}\n";

struct File {
    contents: Vec<u8>,
    meta: RemoteMetadata,
    closed: AtomicBool,
    stall_read: bool,
    reading: Notify,
    close_done: Notify,
}

impl File {
    fn new(contents: &[u8]) -> Self {
        Self {
            contents: contents.into(),
            meta: RemoteMetadata {
                kind: EntryKind::File,
                mode: Some(0o100_600),
                owner: Some(1000),
                len: Some(contents.len() as u64),
                mtime: None,
            },
            closed: AtomicBool::new(false),
            stall_read: false,
            reading: Notify::new(),
            close_done: Notify::new(),
        }
    }
}

impl RemoteRead for File {
    fn entry(&self) -> &RemoteEntry {
        unreachable!("a journal uses the open file's current metadata")
    }

    fn chunk(&self) -> u32 {
        512
    }

    fn read(&self, offset: u64, len: u32) -> BoxFuture<'_, Result<Vec<u8>, SftpError>> {
        Box::pin(async move {
            assert!(!self.closed.load(Ordering::SeqCst));
            assert!(len <= self.chunk());
            self.reading.notify_one();
            if self.stall_read {
                std::future::pending::<()>().await;
            }
            let start = usize::try_from(offset).unwrap();
            let end = start + usize::try_from(len).unwrap();
            self.contents
                .get(start..end)
                .map(<[u8]>::to_vec)
                .ok_or(SftpError::Changed)
        })
    }

    fn fstat(&self) -> BoxFuture<'_, Result<RemoteEntry, SftpError>> {
        unreachable!("the generic metadata omits ownership")
    }

    fn snapshot_metadata(&self) -> BoxFuture<'_, Result<RemoteMetadata, SftpError>> {
        Box::pin(async { Ok(self.meta) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.closed.store(true, Ordering::SeqCst);
            self.close_done.notify_one();
        })
    }
}

#[derive(Default)]
struct Files {
    metadata: BTreeMap<String, Result<RemoteMetadata, &'static str>>,
    handles: Mutex<VecDeque<Arc<File>>>,
}

impl Files {
    fn with_current(first: &Arc<File>, second: &Arc<File>) -> Self {
        Self {
            metadata: BTreeMap::from([(PATH.into(), Ok(first.meta))]),
            handles: Mutex::new(VecDeque::from([Arc::clone(first), Arc::clone(second)])),
        }
    }
}

impl SftpPort for Files {
    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        Box::pin(async move {
            self.metadata
                .get(path)
                .map(|entry| (*entry).map_err(|reason| SftpError::Server(reason.to_owned())))
                .transpose()
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteRead>, SftpError>> {
        Box::pin(async move {
            assert_eq!(path, PATH);
            Ok(self.handles.lock().unwrap().pop_front().unwrap() as Arc<dyn RemoteRead>)
        })
    }

    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        unreachable!()
    }
    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        unreachable!()
    }
    fn canonicalize<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        unreachable!()
    }
    fn mkdir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn remove_file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn remove_dir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn chmod<'a>(&'a self, _: &'a str, _: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn download<'a>(
        &'a self,
        _: &'a Download,
        _: watch::Sender<TransferProgress>,
        _: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        unreachable!()
    }
    fn upload<'a>(
        &'a self,
        _: &'a Upload,
        _: watch::Sender<TransferProgress>,
        _: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        unreachable!()
    }
    fn resume_plan<'a>(
        &'a self,
        _: &'a TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>> {
        unreachable!()
    }
    fn open_write<'a>(
        &'a self,
        _: &'a HostCopy,
        _: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteWrite>, SftpError>> {
        unreachable!()
    }
    fn discard<'a>(&'a self, _: &'a TransferJob) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
}

fn login() -> SnapshotEnv {
    SnapshotEnv {
        home: "/home/journal-user".into(),
        uid: 1000,
        runtime_dir: None,
        config_home: "/home/journal-user/.config".into(),
        state_home: "/home/journal-user/custom-state".into(),
    }
}

#[tokio::test]
async fn a_missing_journal_with_no_rotation_artifacts_is_absent() {
    assert!(
        scan_journal(&Files::default(), &login())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_missing_current_journal_during_rotation_is_unavailable() {
    for artifact in ["events.jsonl.new", "events.jsonl.1", "journal.lock"] {
        let mut files = Files::default();
        files
            .metadata
            .insert(format!("{DIRECTORY}/{artifact}"), Ok(File::new(&[]).meta));
        assert!(scan_journal(&files, &login()).await.is_err(), "{artifact}");
    }
}

#[tokio::test]
async fn a_denied_metadata_request_does_not_count_as_absence() {
    for path in [PATH.to_owned(), format!("{DIRECTORY}/journal.lock")] {
        let mut files = Files::default();
        files
            .metadata
            .insert(path.clone(), Err("permission denied"));
        assert!(scan_journal(&files, &login()).await.is_err(), "{path}");
    }
}

#[tokio::test]
async fn the_cursor_stops_at_the_last_complete_line_even_if_the_journal_grows() {
    let mut bytes = HEADER.to_vec();
    for _ in 0..1700 {
        bytes.extend_from_slice(b"{}\n");
    }
    bytes.extend_from_slice(b"{\"text\":\"\xc3\xa9\"}\n");
    let end = bytes.len() as u64;
    bytes.extend_from_slice(b"{\"text\":");
    let first = Arc::new(File::new(&bytes));
    bytes.extend_from_slice(b"\"next\"}\n");
    let second = Arc::new(File::new(&bytes));
    let files = Files::with_current(&first, &second);

    let cursor = scan_journal(&files, &login()).await.unwrap().unwrap();
    assert_eq!(
        (cursor.generation, cursor.created_ms, cursor.offset),
        (7, 1000, end)
    );
    assert!(first.closed.load(Ordering::SeqCst));
    assert!(second.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn newline_on_the_first_byte_of_the_tail_window_counts_toward_the_cursor() {
    let mut bytes = HEADER[..HEADER.len() - 1].to_vec();
    bytes.resize(4095, b' ');
    bytes.push(b'\n');
    bytes.resize(8191, b'x');
    let file = Arc::new(File::new(&bytes));
    let reopened = Arc::new(File::new(&bytes));
    let files = Files::with_current(&file, &reopened);

    let cursor = scan_journal(&files, &login()).await.unwrap().unwrap();
    assert_eq!(cursor.offset, 4096);
}

#[tokio::test]
async fn a_non_private_path_or_open_handle_is_unavailable() {
    for (kind, owner, mode) in [
        (EntryKind::Link, Some(1000), Some(0o120_600)),
        (EntryKind::File, Some(2000), Some(0o100_600)),
        (EntryKind::File, Some(1000), Some(0o100_640)),
        (EntryKind::File, Some(1000), Some(0o104_600)),
        (EntryKind::File, None, Some(0o100_600)),
    ] {
        let first = Arc::new(File::new(HEADER));
        let mut replaced = File::new(HEADER);
        replaced.meta.kind = kind;
        replaced.meta.owner = owner;
        replaced.meta.mode = mode;
        let replaced = Arc::new(replaced);

        let invalid_path = Files::with_current(&replaced, &first);
        assert!(scan_journal(&invalid_path, &login()).await.is_err());
        assert!(!replaced.closed.load(Ordering::SeqCst));

        let mut invalid_handle = Files::with_current(&first, &first);
        invalid_handle.handles = Mutex::new(VecDeque::from([Arc::clone(&replaced)]));
        assert!(scan_journal(&invalid_handle, &login()).await.is_err());
        assert!(replaced.closed.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn malformed_headers_and_oversized_incomplete_lines_are_unavailable() {
    let oversized = [HEADER, &vec![b'x'; 4096]].concat();
    for bytes in [
        &HEADER[..HEADER.len() - 1],
        &b"{\"generation\":0,\"created_ms\":1000}\n"[..],
        &b"{\"generation\":7,\"created\":1000}\n"[..],
        &b"{\"generation\":7,\"generation\":8,\"created_ms\":1000}\n"[..],
        &oversized[..],
    ] {
        let file = Arc::new(File::new(bytes));
        let files = Files::with_current(&file, &file);
        assert!(scan_journal(&files, &login()).await.is_err());
        assert!(file.closed.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn reopening_the_path_must_witness_the_same_journal() {
    let first = Arc::new(File::new(HEADER));
    for header in [
        &b"{\"generation\":8,\"created_ms\":1000}\n"[..],
        &b"{\"generation\":7,\"created_ms\":1001}\n"[..],
    ] {
        let replacement = Arc::new(File::new(header));
        let files = Files::with_current(&first, &replacement);
        first.closed.store(false, Ordering::SeqCst);
        assert!(scan_journal(&files, &login()).await.is_err());
        assert!(first.closed.load(Ordering::SeqCst));
        assert!(replacement.closed.load(Ordering::SeqCst));
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_stalled_journal_read_closes_its_handle() {
    use std::time::Duration;

    let mut file = File::new(HEADER);
    file.stall_read = true;
    let file = Arc::new(file);
    let files = Files::with_current(&file, &file);
    let task = tokio::spawn(async move { scan_journal(&files, &login()).await });
    tokio::time::timeout(Duration::from_secs(1), file.reading.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), file.close_done.notified())
        .await
        .unwrap();
    assert!(file.closed.load(Ordering::SeqCst));
}

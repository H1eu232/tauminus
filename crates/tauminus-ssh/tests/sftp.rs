// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! SFTP against a real OpenSSH server running `internal-sftp`. sshd runs
//! as the current user, so "remote" paths are on this machine too.

#![cfg(unix)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use support::*;
use tauminus_app::ports::{
    Download, EntryKind, SftpError, SftpPort, SshConnection, SshConnector, TransferJob,
    TransferProgress, Upload,
};
use tauminus_domain::Route;
use tauminus_ssh::{AgentSource, HostKeyStore, RusshConnector};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

const MIB: usize = 1024 * 1024;

struct Setup {
    sshd: Sshd,
    scratch: Scratch,
    connector: RusshConnector,
    target: tauminus_domain::SshTarget,
    _connection: Arc<dyn SshConnection>,
    sftp: Arc<dyn SftpPort>,
}

impl Setup {
    /// SFTP on a new connection, as after a reconnect.
    async fn again(&self) -> (Arc<dyn SshConnection>, Arc<dyn SftpPort>) {
        let connection = self
            .connector
            .connection(
                &self.target,
                ScriptedPrompter::new(vec![]),
                Arc::default(),
                false,
            )
            .await
            .expect("logs in again");
        let sftp = connection.open_sftp().await.expect("sftp starts again");
        (connection, sftp)
    }
}

impl Setup {
    /// A path in the scratch directory, as a string for the server.
    fn remote(&self, name: &str) -> String {
        self.scratch.path(name).to_string_lossy().into_owned()
    }
}

async fn setup() -> Option<Setup> {
    setup_with("internal-sftp").await
}

async fn setup_with(subsystem: &str) -> Option<Setup> {
    let binary = sshd_binary()?;
    let scratch = Scratch::new("sftp");
    keygen(&scratch.0, &["-q", "-t", "ed25519", "-N", "", "-f", "id"]);
    let sshd = Sshd::start(
        &binary,
        &[&scratch.path("id.pub")],
        None,
        SshdOptions {
            extra: vec![format!("Subsystem sftp {subsystem}")],
            ..SshdOptions::default()
        },
    );
    std::fs::write(
        scratch.path("known_hosts"),
        format!("[127.0.0.1]:{} {}", sshd.port, sshd.host_public_key()),
    )
    .unwrap();
    let store = HostKeyStore::new(
        vec![scratch.path("known_hosts")],
        scratch.path("tauminus_known_hosts"),
    );
    let connector = RusshConnector::new(store, Some(scratch.0.clone()), AgentSource::None);
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(&[scratch.path("id")]),
    );
    let connection = connector
        .connection(
            &target,
            ScriptedPrompter::new(vec![]),
            Arc::default(),
            false,
        )
        .await
        .expect("logs in");
    let sftp = connection.open_sftp().await.expect("sftp starts");
    Some(Setup {
        sshd,
        scratch,
        connector,
        target,
        _connection: connection,
        sftp,
    })
}

/// Writes `size` bytes no two MiB of which are alike, so a block copied to
/// the wrong place changes the checksum.
async fn write_pattern(path: &Path, size: usize) {
    let mut file = tokio::io::BufWriter::new(tokio::fs::File::create(path).await.unwrap());
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut block = vec![0_u8; MIB];
    let mut left = size;
    while left > 0 {
        for chunk in block.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let n = left.min(MIB);
        file.write_all(&block[..n]).await.unwrap();
        left -= n;
    }
    file.flush().await.unwrap();
}

async fn sha256(path: &Path) -> Vec<u8> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path).unwrap();
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; MIB];
        loop {
            let read = file.read(&mut buffer).unwrap();
            if read == 0 {
                break hasher.finalize().to_vec();
            }
            hasher.update(&buffer[..read]);
        }
    })
    .await
    .unwrap()
}

fn progress() -> (
    watch::Sender<TransferProgress>,
    watch::Receiver<TransferProgress>,
) {
    watch::channel(TransferProgress::default())
}

fn never() -> watch::Receiver<()> {
    let (stop, receiver) = watch::channel(());
    std::mem::forget(stop);
    receiver
}

fn download(setup: &Setup, remote: &str, local: &str) -> Download {
    Download {
        remote: setup.remote(remote),
        local: setup.scratch.path(local),
        host: "test".into(),
        overwrite: true,
        resume: true,
        max: None,
        owner: 0,
    }
}

fn upload(setup: &Setup, local: &str, remote: &str) -> Upload {
    Upload {
        local: setup.scratch.path(local),
        remote: setup.remote(remote),
        host: "test".into(),
        overwrite: true,
        state: setup.scratch.path("state"),
        resume: true,
        owner: 0,
    }
}

#[tokio::test]
async fn a_folder_opens_for_listing_only_when_the_account_may_read_it() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    let open = setup.remote("open");
    let shut = setup.remote("shut");
    std::fs::create_dir(&open).unwrap();
    std::fs::create_dir(&shut).unwrap();
    for i in 0..3 {
        std::fs::create_dir(format!("{open}/d{i}")).unwrap();
    }
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o300)).unwrap();
    setup.sftp.open_dir(&open).await.unwrap();
    // A root account reads it anyway.
    if std::fs::read_dir(&shut).is_err() {
        assert!(setup.sftp.open_dir(&shut).await.is_err());
    }
    assert!(setup.sftp.open_dir(&setup.remote("nothing")).await.is_err());
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_folder_the_server_opens_but_will_not_read_is_not_listable() {
    // A server that allows OPENDIR and bans READDIR.
    let Some(setup) = setup_with("internal-sftp -P readdir").await else {
        return;
    };
    let open = setup.remote("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::create_dir(format!("{open}/d")).unwrap();
    assert!(setup.sftp.open_dir(&open).await.is_err());
    // A missing folder is refused at the open, as before.
    assert!(setup.sftp.open_dir(&setup.remote("nothing")).await.is_err());
}

#[tokio::test]
async fn files_are_listed_made_moved_and_changed() {
    let Some(setup) = setup().await else { return };
    let dir = setup.remote("tree");
    setup.sftp.mkdir(&dir).await.unwrap();
    std::fs::write(setup.scratch.path("tree/a.txt"), b"hello").unwrap();
    std::os::unix::fs::symlink("a.txt", setup.scratch.path("tree/link")).unwrap();
    let mut entries = setup.sftp.list(&dir).await.unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let summary: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
    assert_eq!(
        summary,
        [("a.txt", EntryKind::File), ("link", EntryKind::Link)]
    );
    assert_eq!(entries[0].size, 5);

    let a = format!("{dir}/a.txt");
    let b = format!("{dir}/b.txt");
    setup.sftp.chmod(&a, 0o640).await.unwrap();
    assert_eq!(setup.sftp.stat(&a).await.unwrap().mode, Some(0o640));
    // A rename never replaces what is there.
    std::fs::write(setup.scratch.path("tree/b.txt"), b"old").unwrap();
    assert!(setup.sftp.rename(&a, &b).await.is_err());
    assert_eq!(
        std::fs::read(setup.scratch.path("tree/b.txt")).unwrap(),
        b"old"
    );
    std::fs::remove_file(setup.scratch.path("tree/b.txt")).unwrap();
    setup.sftp.rename(&a, &b).await.unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("tree/b.txt")).unwrap(),
        b"hello"
    );
    setup.sftp.remove_file(&b).await.unwrap();
    setup
        .sftp
        .remove_file(&format!("{dir}/link"))
        .await
        .unwrap();
    setup.sftp.remove_dir(&dir).await.unwrap();
    assert!(setup.sftp.stat(&dir).await.is_err());
    let home = setup.sftp.canonicalize(".").await.unwrap();
    assert!(home.starts_with('/'), "{home}");
    let missing = setup.sftp.list(&setup.remote("nothing")).await;
    assert!(matches!(missing, Err(SftpError::Server(_))), "{missing:?}");
}

/// A release-build CI step runs this; in a debug build it takes minutes.
#[tokio::test]
#[ignore = "1 GiB; CI runs it in release with --ignored"]
async fn a_gibibyte_goes_up_and_comes_back_unchanged() {
    let Some(setup) = setup().await else { return };
    let size = 1024 * MIB;
    write_pattern(&setup.scratch.path("source"), size).await;
    let (tx, rx) = progress();
    let sent = setup
        .sftp
        .upload(&upload(&setup, "source", "uploaded"), tx, never())
        .await
        .unwrap();
    assert_eq!(sent, size as u64);
    assert_eq!(rx.borrow().done, size as u64);
    let (tx, _) = progress();
    let got = setup
        .sftp
        .download(&download(&setup, "uploaded", "downloaded"), tx, never())
        .await
        .unwrap();
    assert_eq!(got, size as u64);
    let expected = sha256(&setup.scratch.path("source")).await;
    assert_eq!(sha256(&setup.scratch.path("uploaded")).await, expected);
    assert_eq!(sha256(&setup.scratch.path("downloaded")).await, expected);
    // Nothing is left behind.
    assert!(!setup.scratch.path("downloaded.tauminus-part").exists());
    assert!(!setup.scratch.path("uploaded.tauminus-part").exists());
}

/// Starts a transfer and cancels it once `at_least` bytes are in place.
async fn interrupted<F, Fut>(at_least: u64, run: F)
where
    F: FnOnce(watch::Sender<TransferProgress>, watch::Receiver<()>) -> Fut,
    Fut: Future<Output = Result<u64, SftpError>>,
{
    let (tx, mut rx) = progress();
    let (stop, cancel) = watch::channel(());
    let watcher = tokio::spawn(async move {
        let _ = rx.wait_for(|p| p.done >= at_least).await;
        stop.send_replace(());
        // Keep the sender until the transfer saw it.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let result = run(tx, cancel).await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    watcher.abort();
}

#[tokio::test]
async fn an_interrupted_download_resumes_where_it_stopped() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    let job = download(&setup, "remote", "local");
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    assert!(setup.scratch.path("local.tauminus-part").exists());
    assert!(!setup.scratch.path("local").exists());
    let (tx, rx) = progress();
    let moved = setup.sftp.download(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= 16 * MIB as u64, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn an_interrupted_upload_resumes_where_it_stopped() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("local"), size).await;
    let job = upload(&setup, "local", "remote");
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    assert!(
        !setup.scratch.path("remote").exists(),
        "not in place until whole"
    );
    let (tx, rx) = progress();
    let moved = setup.sftp.upload(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed > 0, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

#[tokio::test]
async fn the_plan_of_an_interrupted_download_says_resume_and_a_discard_removes_the_part() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    let planned = TransferJob::Download(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    let plan = setup.sftp.resume_plan(&planned).await.unwrap();
    assert!(
        matches!(plan, tauminus_domain::Start::Resume { offset } if offset >= 8 * MIB as u64),
        "{plan:?}"
    );
    let mut again = job.clone();
    again.resume = false;
    assert_eq!(
        setup
            .sftp
            .resume_plan(&TransferJob::Download(again))
            .await
            .unwrap(),
        tauminus_domain::Start::Fresh
    );
    // A finished file at the destination stays when the part goes.
    tokio::fs::write(setup.scratch.path("local"), b"finished")
        .await
        .unwrap();
    setup.sftp.discard(&planned).await.unwrap();
    assert!(!setup.scratch.path("local.tauminus-part").exists());
    assert!(!setup.scratch.path("local.tauminus-part.info").exists());
    assert_eq!(
        tokio::fs::read(setup.scratch.path("local")).await.unwrap(),
        b"finished"
    );
    setup.sftp.discard(&planned).await.unwrap();
}

#[tokio::test]
async fn the_plan_of_an_interrupted_upload_says_resume_and_a_discard_removes_the_part() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 32 * MIB).await;
    let job = upload(&setup, "local", "remote");
    let planned = TransferJob::Upload(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    let plan = setup.sftp.resume_plan(&planned).await.unwrap();
    assert!(
        matches!(plan, tauminus_domain::Start::Resume { offset } if offset > 0),
        "{plan:?}"
    );
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    assert_eq!(parts(&setup.scratch.0), 1);
    setup.sftp.discard(&planned).await.unwrap();
    assert_eq!(parts(&setup.scratch.0), 0, "the part on the server is gone");
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    assert!(!setup.scratch.path("remote").exists());
    setup.sftp.discard(&planned).await.unwrap();
}

#[tokio::test]
async fn an_upload_record_that_names_another_file_is_not_trusted() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 32 * MIB).await;
    let job = upload(&setup, "local", "remote");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    // The record of the part file now names a file that is no part file:
    // a record written by hand, or one damaged on disk.
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    let part_record = std::fs::read_dir(setup.scratch.path("state"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".upload.part"))
        .expect("the interrupted upload left a part record");
    let text = std::fs::read_to_string(&part_record).unwrap();
    let rest: Vec<&str> = text.lines().skip(1).collect();
    let victim = data_encoding::HEXLOWER.encode(setup.remote("victim").as_bytes());
    std::fs::write(&part_record, format!("{victim}\n{}\n", rest.join("\n"))).unwrap();

    let planned = TransferJob::Upload(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    setup
        .sftp
        .upload(&job, progress().0, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me",
        "the file the record named is neither written nor removed"
    );
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

#[tokio::test]
async fn a_discard_leaves_the_part_file_of_another_source_alone() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("older"), 32 * MIB).await;
    write_pattern(&setup.scratch.path("newer"), 32 * MIB).await;
    // Two files with one name in two places, both downloaded to "local".
    let newer = download(&setup, "newer", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&newer, tx, cancel)
    })
    .await;
    let older = TransferJob::Download(download(&setup, "older", "local"));
    setup.sftp.discard(&older).await.unwrap();
    assert!(setup.scratch.path("local.tauminus-part").exists());
    assert!(setup.scratch.path("local.tauminus-part.info").exists());
    setup
        .sftp
        .discard(&TransferJob::Download(newer))
        .await
        .unwrap();
    assert!(!setup.scratch.path("local.tauminus-part").exists());
}

#[tokio::test]
async fn an_upload_discard_leaves_the_part_file_of_another_local_file_alone() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("one"), 32 * MIB).await;
    write_pattern(&setup.scratch.path("two"), 32 * MIB).await;
    let job = upload(&setup, "one", "remote");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    let other = TransferJob::Upload(upload(&setup, "two", "remote"));
    setup.sftp.discard(&other).await.unwrap();
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    assert_eq!(parts(&setup.scratch.0), 1, "the other file's part stays");
    setup.sftp.discard(&TransferJob::Upload(job)).await.unwrap();
    assert_eq!(parts(&setup.scratch.0), 0);
}

#[tokio::test]
async fn a_discard_by_an_older_owner_leaves_the_part_file_a_newer_run_resumed() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    // The same source to the same file, twice. Both are cut short.
    let mut first = download(&setup, "remote", "local");
    first.owner = 1;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&first, tx, cancel)
    })
    .await;
    let mut second = first.clone();
    second.owner = 2;
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&second, tx, cancel)
    })
    .await;
    // The first job's row is cancelled: its part file is no longer its own.
    setup
        .sftp
        .discard(&TransferJob::Download(first.clone()))
        .await
        .unwrap();
    assert!(setup.scratch.path("local.tauminus-part").exists());
    assert!(setup.scratch.path("local.tauminus-part.info").exists());
    // The second one resumes from there, and the bytes are the source's.
    let (tx, rx) = progress();
    let moved = setup.sftp.download(&second, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= 16 * MIB as u64, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
    assert!(
        !setup
            .scratch
            .path("local.tauminus-part.info.owner")
            .exists()
    );
}

#[tokio::test]
async fn the_current_owner_discards_its_download_part_file() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let mut job = download(&setup, "remote", "local");
    job.owner = 7;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    assert!(
        setup
            .scratch
            .path("local.tauminus-part.info.owner")
            .exists()
    );
    setup
        .sftp
        .discard(&TransferJob::Download(job))
        .await
        .unwrap();
    for name in [
        "local.tauminus-part",
        "local.tauminus-part.info",
        "local.tauminus-part.info.owner",
    ] {
        assert!(!setup.scratch.path(name).exists(), "{name}");
    }
}

#[tokio::test]
async fn a_discard_by_an_older_owner_leaves_the_part_file_a_newer_upload_resumed() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("local"), size).await;
    let mut first = upload(&setup, "local", "remote");
    first.owner = 1;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&first, tx, cancel)
    })
    .await;
    let mut second = first.clone();
    second.owner = 2;
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&second, tx, cancel)
    })
    .await;
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    setup
        .sftp
        .discard(&TransferJob::Upload(first.clone()))
        .await
        .unwrap();
    assert_eq!(
        parts(&setup.scratch.0),
        1,
        "the newer run's part file stays"
    );
    let (tx, rx) = progress();
    let moved = setup.sftp.upload(&second, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= 8 * MIB as u64, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

/// The queue over the real adapter and a real sshd: `Files` with the SSH
/// connector, as the app builds it.
fn queue_over_sshd(setup: &Setup) -> (tauminus_app::Files, tauminus_app::Login) {
    let store = HostKeyStore::new(
        vec![setup.scratch.path("known_hosts")],
        setup.scratch.path("tauminus_known_hosts"),
    );
    let connector = RusshConnector::new(store, Some(setup.scratch.0.clone()), AgentSource::None);
    let connections = Arc::new(tauminus_app::Connections::new(Arc::new(connector)));
    let login = tauminus_app::Login {
        host: tauminus_domain::HostId::parse("test").unwrap(),
        target: setup.target.clone(),
        identity: None,
        credentials: Arc::default(),
    };
    (tauminus_app::Files::new(connections), login)
}

async fn until_row(
    files: &tauminus_app::Files,
    id: u64,
    ready: impl Fn(&tauminus_app::TransferState) -> bool,
) -> tauminus_app::TransferState {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(row) = files.transfers().into_iter().find(|t| t.id == id)
                && ready(&row)
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("row {id} ready: {:?}", files.transfers()))
}

#[tokio::test]
async fn a_download_paused_and_resumed_through_the_queue_matches_its_source() {
    use tauminus_app::TransferStatus;
    let Some(setup) = setup().await else { return };
    let size = 128 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    std::fs::create_dir_all(setup.scratch.path("dl")).unwrap();
    let (files, login) = queue_over_sshd(&setup);
    let session = files
        .open(&login, ScriptedPrompter::new(vec![]))
        .await
        .unwrap();
    let id = files
        .download(
            session,
            &setup.remote("remote"),
            &setup.scratch.path("dl"),
            true,
        )
        .unwrap();
    until_row(&files, id, |t| t.progress.done >= 8 * MIB as u64).await;
    files.pause(id).unwrap();
    let paused = until_row(&files, id, |t| {
        t.status == TransferStatus::Paused && t.resume.is_some()
    })
    .await;
    assert!(
        matches!(paused.resume, Some(tauminus_domain::Start::Resume { offset }) if offset > 0),
        "{paused:?}"
    );
    assert!(
        setup.scratch.path("dl/remote.tauminus-part").exists(),
        "the part file stays"
    );
    files.resume(id).unwrap();
    let done = until_row(&files, id, |t| t.status == TransferStatus::Completed).await;
    assert!(
        done.progress.resumed_from > 0,
        "continued, not restarted: {done:?}"
    );
    assert_eq!(done.progress.done, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("dl/remote")).await,
        sha256(&setup.scratch.path("remote")).await,
        "the resumed file is the source, byte for byte"
    );
}

#[tokio::test]
async fn a_cancelled_upload_through_the_queue_removes_its_part_files() {
    use tauminus_app::TransferStatus;
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 128 * MIB).await;
    std::fs::create_dir_all(setup.scratch.path("out")).unwrap();
    let (files, login) = queue_over_sshd(&setup);
    let session = files
        .open(&login, ScriptedPrompter::new(vec![]))
        .await
        .unwrap();
    let id = files
        .upload(
            session,
            &setup.scratch.path("local"),
            &setup.remote("out"),
            true,
            setup.scratch.path("state"),
        )
        .unwrap();
    until_row(&files, id, |t| t.progress.done >= 8 * MIB as u64).await;
    files.cancel(id);
    until_row(&files, id, |t| t.status == TransferStatus::Cancelled).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leftovers = std::fs::read_dir(setup.scratch.path("out")).map_or(0, Iterator::count);
    assert_eq!(leftovers, 0);
}

#[tokio::test]
async fn a_source_changed_since_the_partial_copy_starts_over() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    // The file on the server is now a different one of the same size.
    let mut bytes = std::fs::read(setup.scratch.path("remote")).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(setup.scratch.path("remote"), &bytes).unwrap();
    let modified = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(setup.scratch.path("remote"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let (tx, rx) = progress();
    setup.sftp.download(&job, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(std::fs::read(setup.scratch.path("local")).unwrap(), bytes);
}

#[tokio::test]
async fn a_link_planted_where_the_partial_copy_goes_is_not_followed() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("remote"), b"from the server").unwrap();
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(
        setup.scratch.path("victim"),
        setup.scratch.path("local.tauminus-part"),
    )
    .unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .download(&download(&setup, "remote", "local"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        std::fs::read(setup.scratch.path("local")).unwrap(),
        b"from the server"
    );
}

#[tokio::test]
async fn an_existing_file_is_kept_unless_asked() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("remote"), b"new").unwrap();
    std::fs::write(setup.scratch.path("local"), b"mine").unwrap();
    let mut job = download(&setup, "remote", "local");
    job.overwrite = false;
    let (tx, _) = progress();
    let result = setup.sftp.download(&job, tx, never()).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    assert_eq!(std::fs::read(setup.scratch.path("local")).unwrap(), b"mine");
    let mut job = upload(&setup, "local", "remote");
    job.overwrite = false;
    let (tx, _) = progress();
    let result = setup.sftp.upload(&job, tx, never()).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    // An empty file goes both ways too.
    std::fs::write(setup.scratch.path("empty"), b"").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "empty", "empty-remote"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("empty-remote")).unwrap(),
        b""
    );
}

#[tokio::test]
async fn a_download_cut_off_by_a_dropped_connection_resumes_on_the_next_one() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    let job = download(&setup, "remote", "local");
    let (tx, mut rx) = progress();
    let killer = async {
        let _ = rx.wait_for(|p| p.done >= 16 * MIB as u64).await;
        setup.sshd.kill_sessions();
    };
    let (result, ()) = tokio::join!(setup.sftp.download(&job, tx, never()), killer);
    assert!(matches!(result, Err(SftpError::Closed)), "{result:?}");
    let (_connection, sftp) = setup.again().await;
    let (tx, rx) = progress();
    let moved = sftp.download(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= 16 * MIB as u64, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn an_upload_replaces_a_link_at_the_target_and_never_writes_through_it() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(setup.scratch.path("victim"), setup.scratch.path("target")).unwrap();
    std::fs::write(setup.scratch.path("local"), b"new content").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "target"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    let target = std::fs::symlink_metadata(setup.scratch.path("target")).unwrap();
    assert!(target.is_file(), "the link was replaced by the file");
    assert_eq!(
        std::fs::read(setup.scratch.path("target")).unwrap(),
        b"new content"
    );
}

#[tokio::test]
async fn an_upload_keeps_the_targets_mode_without_setuid() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("tool"), b"old").unwrap();
    std::fs::set_permissions(
        setup.scratch.path("tool"),
        std::fs::Permissions::from_mode(0o4750),
    )
    .unwrap();
    std::fs::write(setup.scratch.path("local"), b"new").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "tool"), tx, never())
        .await
        .unwrap();
    let mode = std::fs::metadata(setup.scratch.path("tool"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o750);
    // No partial copy is left beside it.
    let leftovers: Vec<_> = std::fs::read_dir(&setup.scratch.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tauminus-part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn a_source_that_changes_during_the_copy_is_reported_not_kept() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 64 * MIB).await;
    let job = download(&setup, "remote", "local");
    let (tx, mut rx) = progress();
    let remote = setup.scratch.path("remote");
    let grow = async {
        let _ = rx.wait_for(|p| p.done >= 16 * MIB as u64).await;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&remote)
            .unwrap();
        std::io::Write::write_all(&mut file, b"more").unwrap();
    };
    let (result, ()) = tokio::join!(setup.sftp.download(&job, tx, never()), grow);
    assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
    assert!(
        !setup.scratch.path("local").exists(),
        "nothing mixed is kept"
    );
}

#[tokio::test]
async fn a_partial_copy_whose_tail_differs_starts_over() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    // The record still matches, but the bytes before the resume point do
    // not: someone wrote into the partial copy.
    let part = setup.scratch.path("local.tauminus-part");
    let mut bytes = std::fs::read(&part).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&part, &bytes).unwrap();
    let (tx, rx) = progress();
    setup.sftp.download(&job, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn a_link_planted_at_a_guessed_partial_name_is_never_written() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(
        setup.scratch.path("victim"),
        setup.scratch.path("target.tauminus-part"),
    )
    .unwrap();
    std::fs::write(setup.scratch.path("local"), b"uploaded").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "target"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        std::fs::read(setup.scratch.path("target")).unwrap(),
        b"uploaded"
    );
}

#[tokio::test]
async fn a_new_file_keeps_the_local_files_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("secret"), b"token").unwrap();
    std::fs::set_permissions(
        setup.scratch.path("secret"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "secret", "uploaded-secret"), tx, never())
        .await
        .unwrap();
    let mode = std::fs::metadata(setup.scratch.path("uploaded-secret"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "never wider than the source");
}

#[tokio::test]
async fn an_upload_lands_where_the_server_refuses_to_set_modes() {
    let Some(setup) = setup_with("internal-sftp -P fsetstat,setstat").await else {
        return;
    };
    std::fs::write(setup.scratch.path("plain"), b"content").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "plain", "landed"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("landed")).unwrap(),
        b"content"
    );
    let left: Vec<_> = std::fs::read_dir(&setup.scratch.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part"))
        .collect();
    assert!(left.is_empty(), "no partial file left: {left:?}");
}

#[tokio::test]
async fn two_downloads_to_one_file_never_finish_with_the_other_ones_bytes() {
    let Some(setup) = setup().await else { return };
    let big: Vec<u8> = (0..16 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let small = vec![7u8; 256 * 1024 * 1024];
    std::fs::write(setup.scratch.path("big"), &big).unwrap();
    std::fs::write(setup.scratch.path("small"), &small).unwrap();
    std::fs::create_dir(setup.scratch.path("d")).unwrap();
    std::os::unix::fs::symlink(setup.scratch.path("d"), setup.scratch.path("d2")).unwrap();
    let first = download(&setup, "big", "d/x");
    let second = download(&setup, "small", "d2/x");
    let (tx1, mut rx1) = progress();
    let (tx2, _) = progress();
    let sftp = Arc::clone(&setup.sftp);
    let one = tokio::spawn(async move { sftp.download(&first, tx1, never()).await });
    rx1.wait_for(|p| p.done >= 2 * 1024 * 1024).await.unwrap();
    let two = setup.sftp.download(&second, tx2, never()).await;
    let one = one.await.unwrap();
    let landed = std::fs::read(setup.scratch.path("d/x")).unwrap_or_default();
    // Whichever finished Ok, the file holds that one's bytes.
    match (one, two) {
        (Ok(_), Ok(_)) => assert!(landed == small || landed == big),
        (Ok(_), Err(_)) => assert!(landed == big, "the first said Done"),
        (Err(_), Ok(_)) => assert!(landed == small, "the second said Done"),
        (Err(a), Err(b)) => panic!("both failed: {a} / {b}"),
    }
}

mod host_to_host {
    //! A copy from one sshd to another through this machine. Both servers
    //! run as the current user, so each "host" is a scratch folder.

    use std::collections::BTreeSet;

    use tauminus_app::copy::copy;
    use tauminus_app::ports::HostCopy;

    use super::*;

    fn job(a: &Setup, b: &Setup, from: &str, to: &str) -> HostCopy {
        HostCopy {
            from: a.remote(from),
            from_host: "a".into(),
            to: b.remote(to),
            to_host: "b".into(),
            from_login: String::new(),
            to_login: String::new(),
            overwrite: true,
            // A local folder for the small record a resume needs.
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        }
    }

    /// Names in the system's temp folder.
    fn temp_names() -> BTreeSet<String> {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Every file of at least 1 MiB under `dir`, by path relative to it.
    fn big_files(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_owned()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(next).unwrap().filter_map(Result::ok) {
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    stack.push(entry.path());
                } else if meta.len() >= MIB as u64 {
                    found.push(
                        entry
                            .path()
                            .strip_prefix(dir)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        found.sort();
        found
    }

    #[tokio::test]
    async fn a_100_mb_copy_matches_by_checksum_and_leaves_no_file_in_the_temp_folder() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        let size = 100 * MIB;
        write_pattern(&a.scratch.path("source"), size).await;
        let before = temp_names();
        let (tx, rx) = progress();
        let moved = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            tx,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(moved, size as u64);
        assert_eq!(rx.borrow().done, size as u64);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
        // No temporary file: nothing new in the temp folder that holds file
        // data. Entries other tests make there meanwhile are small or are
        // folders, so only a new file of the data's order (1 MiB or more),
        // or one named as a part file, counts.
        let temp = std::env::temp_dir();
        let left: Vec<String> = temp_names()
            .difference(&before)
            .filter(|name| {
                let big = std::fs::symlink_metadata(temp.join(name))
                    .is_ok_and(|m| m.is_file() && m.len() >= MIB as u64);
                big || name.contains(".tauminus-part")
            })
            .cloned()
            .collect();
        assert!(left.is_empty(), "left in the temp folder: {left:?}");
        assert_eq!(big_files(&a.scratch.0), ["source"]);
        assert_eq!(big_files(&b.scratch.0), ["target"]);
        // No part file or record is left on either server or here.
        let leftovers = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part"))
                .count()
        };
        assert_eq!(leftovers(&b.scratch.0), 0);
        assert_eq!(
            std::fs::read_dir(a.scratch.path("state")).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn mtime_and_mode_arrive_and_a_0600_file_stays_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 3 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let when = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        std::fs::File::options()
            .write(true)
            .open(a.scratch.path("source"))
            .unwrap()
            .set_modified(when)
            .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let meta = std::fs::metadata(b.scratch.path("target")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(meta.modified().unwrap(), when);
        // Over a wider file already there, nothing gets wider than either.
        std::fs::write(b.scratch.path("wide"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("wide"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "wide"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let meta = std::fs::metadata(b.scratch.path("wide")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o640);
    }

    #[tokio::test]
    async fn an_interrupted_copy_resumes_from_the_destination_part_file() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        let size = 64 * MIB;
        write_pattern(&a.scratch.path("source"), size).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(16 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert!(
            !b.scratch.path("target").exists(),
            "not in place until whole"
        );
        let parts = std::fs::read_dir(&b.scratch.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count();
        assert_eq!(parts, 1, "the part file waits on the destination");
        let planned = TransferJob::Copy(copy_job.clone());
        let plan = b.sftp.resume_plan(&planned).await.unwrap();
        assert!(
            matches!(plan, tauminus_domain::Start::Resume { offset } if offset > 0),
            "{plan:?}"
        );
        let (tx, rx) = progress();
        let moved = copy(&*a.sftp, &*b.sftp, &copy_job, tx, never())
            .await
            .unwrap();
        let resumed = rx.borrow().resumed_from;
        assert!(resumed > 0, "resumed from {resumed}");
        assert_eq!(moved + resumed, size as u64);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_copy_onto_its_own_source_is_refused_and_the_source_is_not_replaced() {
        use std::os::unix::fs::MetadataExt;
        let Some(a) = setup().await else { return };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let inode = std::fs::metadata(a.scratch.path("source")).unwrap().ino();
        let mut same = job(&a, &a, "source", "source");
        same.to_host = same.from_host.clone();
        let result = copy(&*a.sftp, &*a.sftp, &same, progress().0, never()).await;
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        let after = std::fs::metadata(a.scratch.path("source")).unwrap();
        assert_eq!(after.ino(), inode, "the source file was not replaced");
        assert_eq!(after.len(), 2 * MIB as u64);
    }

    /// Part files named for copies on `dir`.
    fn part_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    }

    #[tokio::test]
    async fn a_copy_whose_finish_fails_leaves_no_part_file_when_it_cannot_resume() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 3 * MIB).await;
        // The target is a folder: the bytes arrive, the rename cannot.
        std::fs::create_dir(b.scratch.path("target")).unwrap();
        let mut copy_job = job(&a, &b, "source", "target");
        copy_job.resume = false;
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(part_files(&b.scratch.0), 0, "no orphan part file");
        assert!(b.scratch.path("target").is_dir());
        assert_eq!(
            std::fs::read_dir(a.scratch.path("state")).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn an_older_owner_cannot_discard_the_part_file_a_newer_one_took() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let mut newer = job(&a, &b, "source", "target");
        newer.owner = 7;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &newer, tx, cancel)
        })
        .await;
        let mut older = newer.clone();
        older.owner = 5;
        b.sftp.discard(&TransferJob::Copy(older)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "the newer owner's file stays");
        b.sftp.discard(&TransferJob::Copy(newer)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    fn state_entries(a: &Setup) -> usize {
        std::fs::read_dir(a.scratch.path("state")).map_or(0, Iterator::count)
    }

    #[tokio::test]
    async fn the_owner_file_goes_with_the_record_however_a_copy_ends() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // Complete.
        let mut done = job(&a, &b, "source", "target");
        done.owner = 9;
        copy(&*a.sftp, &*b.sftp, &done, progress().0, never())
            .await
            .unwrap();
        assert_eq!(state_entries(&a), 0, "after a completed copy");
        // The target appears while it runs: Exists at the rename.
        let mut refusing = job(&a, &b, "source", "other");
        refusing.owner = 9;
        refusing.overwrite = false;
        let (tx, mut rx) = progress();
        let target = b.scratch.path("other");
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 8 * MIB as u64).await;
            std::fs::write(target, b"theirs").unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &refusing, tx, never()).await;
        watcher.abort();
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(state_entries(&a), 0, "after the Exists path");
        assert_eq!(part_files(&b.scratch.0), 0);
        // Stopped, with nothing to resume.
        let mut fresh = job(&a, &b, "source", "third");
        fresh.owner = 9;
        fresh.resume = false;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &fresh, tx, cancel)
        })
        .await;
        assert_eq!(state_entries(&a), 0, "after an abort that keeps nothing");
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_resumed_part_file_is_the_resumer_s_and_an_older_owner_cannot_discard_it() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut first = job(&a, &b, "source", "target");
        first.owner = 5;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &first, tx, cancel)
        })
        .await;
        let mut second = first.clone();
        second.owner = 7;
        interrupted(24 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &second, tx, cancel)
        })
        .await;
        b.sftp.discard(&TransferJob::Copy(first)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "the resumer's file stays");
        b.sftp.discard(&TransferJob::Copy(second)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_state_folder_that_cannot_be_written_fails_a_resume_and_the_next_one_works() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let mut copy_job = job(&a, &b, "source", "target");
        copy_job.owner = 5;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        let state = a.scratch.path("state");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut again = copy_job.clone();
        again.owner = 6;
        let blocked = copy(&*a.sftp, &*b.sftp, &again, progress().0, never()).await;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(blocked.is_err(), "{blocked:?}");
        // The failed try left the part file for the one after it.
        let moved = copy(&*a.sftp, &*b.sftp, &again, progress().0, never())
            .await
            .unwrap();
        assert!(moved < 32 * MIB as u64, "resumed, moved {moved}");
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_part_file_left_by_an_earlier_run_is_anyone_s_to_discard() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        // Owner tokens: the run in the high bits, the item id below.
        let shift = tauminus_app::ports::OWNER_ID_BITS;
        let mut earlier = job(&a, &b, "source", "target");
        earlier.owner = (6 << shift) | 9;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &earlier, tx, cancel)
        })
        .await;
        // Same run, another item: refused. Another run: its owner is gone.
        let mut same_run = earlier.clone();
        same_run.owner = (6 << shift) | 3;
        b.sftp.discard(&TransferJob::Copy(same_run)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1);
        let mut later = earlier.clone();
        later.owner = (7 << shift) | 3;
        b.sftp.discard(&TransferJob::Copy(later)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_zero_byte_file_still_copies() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        std::fs::write(a.scratch.path("empty"), b"").unwrap();
        let moved = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "empty", "empty"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(moved, 0);
        assert_eq!(std::fs::metadata(b.scratch.path("empty")).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_read_only_source_and_a_read_only_destination_keep_their_modes() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let mode = |dir: &Setup, name: &str| {
            std::fs::metadata(dir.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode(&b, "target"), 0o400);
        // Replacing an existing 0400 file: the narrower of the two.
        std::fs::write(b.scratch.path("old"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("old"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "old"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode(&b, "old"), 0o400);
        assert_eq!(
            sha256(&b.scratch.path("old")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_server_that_refuses_to_set_modes_never_publishes_a_wider_file() {
        use std::os::unix::fs::PermissionsExt;
        let Some(a) = setup().await else { return };
        let Some(b) = setup_with("internal-sftp -P setstat,fsetstat").await else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        // 0400 asked, 0600 is all the server leaves: refused, part kept.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        let copy_job = job(&a, &b, "source", "target");
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        let Err(SftpError::Server(why)) = &result else {
            panic!("{result:?}");
        };
        assert!(why.contains("mode"), "{why}");
        assert!(!b.scratch.path("target").exists(), "nothing is published");
        assert_eq!(
            part_files(&b.scratch.0),
            1,
            "the part file waits for a resume"
        );
        // 0644 asked: the file stays 0600, narrower, and is published.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mut wide = job(&a, &b, "source", "wide");
        wide.owner = 2;
        copy(&*a.sftp, &*b.sftp, &wide, progress().0, never())
            .await
            .unwrap();
        let mode = std::fs::metadata(b.scratch.path("wide"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[tokio::test]
    async fn a_refused_rename_keeps_the_part_file_and_says_so_while_a_real_conflict_still_ends_exists()
     {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, mut rx) = progress();
        let folder = b.scratch.0.clone();
        // The folder turns read-only once the bytes are in: the rename of
        // the part file into place is refused, and nothing is in the way.
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            matches!(&result, Err(SftpError::Server(_))),
            "a refusal is not a conflict: {result:?}"
        );
        assert_eq!(part_files(&b.scratch.0), 1, "the part file is kept");
        assert!(state_entries(&a) > 0, "and its records");
        assert!(!b.scratch.path("target").exists());
        // The next try goes through, and leaves nothing behind.
        copy(&*a.sftp, &*b.sftp, &keeping, progress().0, never())
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn special_bits_of_the_source_are_not_propagated() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755, "no setuid on the copy");
    }

    #[tokio::test]
    async fn a_dropped_open_leaves_no_part_file_and_no_handle_however_far_it_got() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let copy_job = job(&a, &b, "source", "target");
        // Drop the open after longer and longer waits: some land before the
        // part file exists, some after it was made and before it was
        // recorded, some after it all.
        for micros in [0_u64, 100, 300, 600, 1000, 2000, 4000, 8000, 20_000] {
            let opening = b.sftp.open_write(&copy_job, &entry);
            // An open that finished in time is the copy's: it ends it.
            if let Ok(Ok(writer)) =
                tokio::time::timeout(Duration::from_micros(micros), opening).await
            {
                writer.abort(false).await;
            }
            // The background cleanup of a guard.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(part_files(&b.scratch.0), 0, "after {micros} us");
        }
        reader.close().await;
    }

    #[tokio::test]
    async fn replacing_a_0600_file_keeps_it_0600_and_an_absent_target_gets_the_source_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mode = |name: &str| {
            std::fs::metadata(b.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        std::fs::write(b.scratch.path("secret"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("secret"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "secret"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("secret"), 0o600, "a 0600 file stays 0600");
        // Confirmed absent: the source's mode, narrowed to what it has.
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "fresh"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("fresh"), 0o644);
    }

    /// Writes the part of an upload for `target` on `b` that stops early,
    /// recorded in `a`'s state folder under host "b".
    async fn interrupted_upload(a: &Setup, b: &Setup, target: &str) {
        let up = Upload {
            local: a.scratch.path("source"),
            remote: b.remote(target),
            host: "b".into(),
            overwrite: true,
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        };
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
    }

    #[tokio::test]
    async fn a_retry_that_cannot_resume_removes_the_old_part_file_first() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 1);
        // The source is saved again: its time differs, so the part cannot
        // be continued.
        std::fs::File::options()
            .write(true)
            .open(a.scratch.path("source"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 1, "the old one went, one is left");
        copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never())
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_record_of_another_transfer_is_left_alone() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // An upload to the same target left a part file and a record.
        interrupted_upload(&a, &b, "target").await;
        assert_eq!(part_files(&b.scratch.0), 1);
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(
            part_files(&b.scratch.0),
            2,
            "the other transfer's file stays"
        );
    }

    #[tokio::test]
    async fn a_target_that_appears_during_the_copy_is_never_replaced_by_a_wider_file() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let appear = |b: &Setup, rx: watch::Receiver<TransferProgress>| {
            let target = b.scratch.path("target");
            tokio::spawn(async move {
                let mut rx = rx;
                let _ = rx.wait_for(|p| p.done >= 8 * MIB as u64).await;
                std::fs::write(&target, b"theirs").unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            })
        };
        // Replacing is allowed: the file that appeared (0600) is replaced
        // by a copy no wider than it.
        let (tx, rx) = progress();
        let watcher = appear(&b, rx);
        let copy_job = job(&a, &b, "source", "target");
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, tx, never()).await;
        watcher.abort();
        if result.is_ok() {
            let mode = std::fs::metadata(b.scratch.path("target"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o7777, 0o600, "never wider than what it replaced");
        }
        // Not replacing: what appeared is untouched.
        std::fs::remove_file(b.scratch.path("target")).ok();
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, rx) = progress();
        let watcher = appear(&b, rx);
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"theirs");
        assert_eq!(part_files(&b.scratch.0), 0, "the part file went");
    }

    #[tokio::test]
    async fn an_upload_and_a_copy_to_one_target_keep_their_own_part_files_and_records() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // A failed upload, then a copy to the same destination.
        let up = Upload {
            local: a.scratch.path("source"),
            remote: b.remote("target"),
            host: "b".into(),
            overwrite: true,
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        };
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 2);
        // The upload still resumes from its own part file.
        let (tx, rx) = progress();
        b.sftp.upload(&up, tx, never()).await.unwrap();
        assert!(rx.borrow().resumed_from > 0, "the upload resumed");
        assert_eq!(part_files(&b.scratch.0), 1, "the copy's part file stays");
        // And the copy's own discard finds its part file.
        b.sftp
            .discard(&TransferJob::Copy(copy_job.clone()))
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        // The other way round: the copy resumes, the upload is discarded.
        std::fs::remove_file(b.scratch.path("target")).unwrap();
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        b.sftp
            .discard(&TransferJob::Upload(up.clone()))
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "only the upload's went");
        let (tx, rx) = progress();
        copy(&*a.sftp, &*b.sftp, &copy_job, tx, never())
            .await
            .unwrap();
        assert!(rx.borrow().resumed_from > 0, "the copy resumed");
    }

    #[tokio::test]
    async fn a_part_file_that_cannot_be_removed_keeps_its_records_until_a_discard_can() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, mut rx) = progress();
        let folder = b.scratch.0.clone();
        // The target appears and the folder turns read-only: the lookup
        // finds the target, and the part file cannot be removed.
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            std::fs::write(folder.join("target"), b"theirs").unwrap();
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "{result:?}");
        assert_eq!(part_files(&b.scratch.0), 1, "the part file is still there");
        assert!(state_entries(&a) > 0, "and its records name it");
        b.sftp.discard(&TransferJob::Copy(keeping)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
    }

    #[tokio::test]
    async fn a_symlink_source_replaced_through_a_link_to_its_folder_is_refused() {
        use std::os::unix::fs::symlink;
        let Some(a) = setup().await else { return };
        std::fs::create_dir(a.scratch.path("d")).unwrap();
        std::fs::create_dir(a.scratch.path("e")).unwrap();
        write_pattern(&a.scratch.path("e/real"), MIB).await;
        symlink(a.scratch.path("e/real"), a.scratch.path("d/link")).unwrap();
        symlink(a.scratch.path("d"), a.scratch.path("alias")).unwrap();
        let mut same = job(&a, &a, "d/link", "alias/link");
        same.to_host = same.from_host.clone();
        let result = copy(&*a.sftp, &*a.sftp, &same, progress().0, never()).await;
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(
            std::fs::read_link(a.scratch.path("d/link")).unwrap(),
            a.scratch.path("e/real"),
            "the source link is still a link to its file"
        );
    }

    /// Entries of `dir` left by a swap or a probe.
    fn swap_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // The aside names of a swap and the probe files of the rename
            // check.
            .filter(|n| n.contains(".tauminus-old-") || n.starts_with(".tmp-"))
            .collect()
    }

    #[tokio::test]
    async fn replacing_swaps_the_target_aside_and_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let mode = |name: &str| {
            std::fs::metadata(b.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        // A 0644 target replaced by a 0644 source.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::write(b.scratch.path("t644"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("t644"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "t644"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("t644"), 0o644);
        assert_eq!(
            sha256(&b.scratch.path("t644")).await,
            sha256(&a.scratch.path("source")).await
        );
        // A 0400 target keeps 0400.
        std::fs::write(b.scratch.path("t400"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("t400"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "t400"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("t400"), 0o400);
        // A folder is not replaced.
        std::fs::create_dir(b.scratch.path("folder")).unwrap();
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "folder"),
            progress().0,
            never(),
        )
        .await;
        assert!(result.is_err(), "{result:?}");
        assert!(b.scratch.path("folder").is_dir());
        assert_eq!(swap_leftovers(&b.scratch.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_0600_file_that_appears_is_never_replaced_by_a_wider_one_whoever_wins() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        // A 0644 target is there at the start; before the end a 0600 file
        // takes its place.
        std::fs::write(b.scratch.path("target"), b"first").unwrap();
        std::fs::set_permissions(
            b.scratch.path("target"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let (tx, mut rx) = progress();
        let target = b.scratch.path("target");
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            let secret = target.with_extension("secret");
            std::fs::write(&secret, b"secret").unwrap();
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::rename(&secret, &target).unwrap();
        });
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            tx,
            never(),
        )
        .await;
        watcher.abort();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        if result.is_ok() {
            assert_eq!(mode & 0o7777, 0o600, "published over a 0600 file: no wider");
        } else {
            assert_eq!(
                std::fs::read(b.scratch.path("target")).unwrap(),
                b"secret",
                "{result:?}"
            );
        }
        assert!(
            swap_leftovers(&b.scratch.0).is_empty() || result.is_err(),
            "a finished copy leaves nothing aside"
        );
    }

    #[tokio::test]
    async fn a_copy_continues_a_part_file_only_with_the_same_logins() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut first = job(&a, &b, "source", "target");
        first.from_login = "login-a".into();
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &first, tx, cancel)
        })
        .await;
        // The source login changed: the part file of the other is removed
        // and the copy starts from 0, leaving exactly one part file.
        let mut edited = first.clone();
        edited.from_login = "login-b".into();
        let (tx, rx) = progress();
        let watcher_rx = rx.clone();
        let (stop, cancel) = watch::channel(());
        let stopper = tokio::spawn(async move {
            let mut rx = watcher_rx;
            let _ = rx.wait_for(|p| p.done >= 4 * MIB as u64).await;
            stop.send_replace(());
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let result = copy(&*a.sftp, &*b.sftp, &edited, tx, cancel).await;
        stopper.abort();
        assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
        assert_eq!(rx.borrow().resumed_from, 0, "it started over");
        assert_eq!(part_files(&b.scratch.0), 1, "the old part file went");
        // The same login continues.
        let (tx, rx) = progress();
        copy(&*a.sftp, &*b.sftp, &edited, tx, never())
            .await
            .unwrap();
        assert!(rx.borrow().resumed_from > 0, "the same logins resume");
    }

    /// A copy of `source` to `target` on `b` whose finish is dropped after
    /// `micros`: the swap is cut wherever the time falls.
    async fn cut_finish(a: &Setup, b: &Setup, micros: u64) {
        use tauminus_app::ports::CopyMeta;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let copy_job = job(a, b, "source", "target");
        let writer = b.sftp.open_write(&copy_job, &entry).await.unwrap();
        let chunk = u64::from(reader.chunk().min(writer.chunk()));
        let mut at = 0;
        while at < entry.size {
            let len = (entry.size - at).min(chunk);
            let data = reader.read(at, u32::try_from(len).unwrap()).await.unwrap();
            // As the copy loop does: fed in order, then written.
            writer.feed(at, &data);
            writer.write(at, data).await.unwrap();
            at += len;
        }
        writer.acked(entry.size);
        let meta = CopyMeta {
            mode: entry.mode,
            modified: entry.modified,
        };
        let _ = tokio::time::timeout(Duration::from_micros(micros), writer.finish(meta)).await;
        reader.close().await;
        // What was in flight reaches the server.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    fn aside_files(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-old-"))
            .map(|e| e.path())
            .collect()
    }

    #[tokio::test]
    async fn a_swap_cut_short_is_settled_before_the_next_try_judges_the_target() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        for micros in [
            0_u64, 300, 600, 1000, 1500, 2000, 3000, 4000, 6000, 9000, 15_000, 40_000,
        ] {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            cut_finish(&a, &b, micros).await;
            // The retry: whatever state the cut left, the original is put
            // back first, so the mode is judged by it and never by an
            // absent path.
            let result = copy(
                &*a.sftp,
                &*b.sftp,
                &job(&a, &b, "source", "target"),
                progress().0,
                never(),
            )
            .await;
            if let Err(SftpError::Server(why)) = &result {
                // The cut left a file at the target that nothing proves is
                // the copy's: the original is kept, never deleted on a
                // guess, and the error names it. Clear it by hand.
                assert!(why.contains(".tauminus-old-"), "after {micros} us: {why}");
                let aside = aside_files(&b.scratch.0);
                assert_eq!(aside.len(), 1, "after {micros} us");
                assert_eq!(std::fs::read(&aside[0]).unwrap(), b"original");
                std::fs::remove_file(&aside[0]).unwrap();
                for entry in std::fs::read_dir(a.scratch.path("state"))
                    .unwrap()
                    .flatten()
                {
                    std::fs::remove_file(entry.path()).unwrap();
                }
                for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .contains(".tauminus-part-")
                    {
                        std::fs::remove_file(entry.path()).unwrap();
                    }
                }
                continue;
            }
            result.unwrap_or_else(|e| panic!("after {micros} us: {e:?}"));
            let mode = std::fs::metadata(b.scratch.path("target"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o7777,
                0o600,
                "never wider than the original, after {micros} us"
            );
            assert_eq!(
                sha256(&b.scratch.path("target")).await,
                sha256(&a.scratch.path("source")).await,
                "{micros} us"
            );
            assert_eq!(
                aside_files(&b.scratch.0),
                Vec::<std::path::PathBuf>::new(),
                "after {micros} us"
            );
            assert_eq!(part_files(&b.scratch.0), 0, "after {micros} us");
            assert_eq!(
                state_entries(&a),
                0,
                "the swap record is cleared, after {micros} us"
            );
        }
    }

    #[tokio::test]
    async fn a_foreign_file_at_the_target_of_a_cut_swap_is_never_replaced() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, _record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        // A foreign file takes the empty target; the part file still waits.
        std::fs::write(b.scratch.path("target"), b"foreign").unwrap();
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await;
        let Err(SftpError::Server(why)) = &result else {
            panic!("{result:?}");
        };
        assert!(why.contains(".tauminus-old-"), "names the original: {why}");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"foreign");
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
    }

    fn swap_files(a: &Setup) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(a.scratch.path("state"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "swap"))
            .collect()
    }

    /// Cuts a swap until the original is aside and the target empty, with
    /// its record in the state folder. Returns the aside file and the record.
    async fn cut_to_aside(
        a: &Setup,
        b: &Setup,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        for micros in (0..80).map(|n| n * 300) {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            cut_finish(a, b, micros).await;
            let aside = aside_files(&b.scratch.0);
            let record = swap_files(a);
            if aside.len() == 1 && !b.scratch.path("target").exists() && record.len() == 1 {
                return Some((aside[0].clone(), record[0].clone()));
            }
            // Not the state wanted: settle it and try the next delay.
            let _ = copy(
                &*a.sftp,
                &*b.sftp,
                &job(a, b, "source", "target"),
                progress().0,
                never(),
            )
            .await;
            for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(".tauminus-part-") || name.contains(".tauminus-old-") {
                    std::fs::remove_file(entry.path()).ok();
                }
            }
            for entry in std::fs::read_dir(a.scratch.path("state"))
                .unwrap()
                .flatten()
            {
                std::fs::remove_file(entry.path()).ok();
            }
        }
        None
    }

    /// Everything in `dir`, with contents, to see that nothing changed.
    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut all: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                // The scratch folder also holds the sshd's own files.
                name == "target" || name.contains(".tauminus-") || name.starts_with(".tmp-")
            })
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap_or_default(),
                )
            })
            .collect();
        all.sort();
        all
    }

    #[tokio::test]
    async fn a_swap_record_that_cannot_be_trusted_stops_the_copy_before_the_target_is_touched() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        let good = std::fs::read(&record).unwrap();
        let before = snapshot(&b.scratch.0);
        let broken: [(&str, Vec<u8>); 4] = [
            ("truncated", b"tauminus-swap 2\nmo".to_vec()),
            (
                "unknown version",
                b"tauminus-swap 9\nmoved\n00\n00\n00\n".to_vec(),
            ),
            ("extra fields", [good.clone(), b"00\n".to_vec()].concat()),
            ("empty", Vec::new()),
        ];
        let try_copy = || async {
            copy(
                &*a.sftp,
                &*b.sftp,
                &job(&a, &b, "source", "target"),
                progress().0,
                never(),
            )
            .await
        };
        for (what, bytes) in broken {
            std::fs::write(&record, &bytes).unwrap();
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
            let result = try_copy().await;
            let Err(SftpError::Server(why)) = &result else {
                panic!("{what}: {result:?}");
            };
            assert!(why.contains("replacement"), "{what}: {why}");
            assert_eq!(
                snapshot(&b.scratch.0),
                before,
                "{what}: nothing at the target changed"
            );
            assert_eq!(
                std::fs::read(&record).unwrap(),
                bytes,
                "{what}: kept as it was"
            );
        }
        // Unreadable.
        std::fs::write(&record, &good).unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = try_copy().await;
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(&result, Err(SftpError::Server(_))), "{result:?}");
        assert_eq!(
            snapshot(&b.scratch.0),
            before,
            "unreadable: nothing changed"
        );
        // A good record is settled: the original goes back, then the copy.
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        try_copy().await.unwrap();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
        assert_eq!(swap_files(&a), Vec::<std::path::PathBuf>::new());
    }

    #[tokio::test]
    async fn a_foreign_file_and_a_removed_part_never_get_the_original_deleted() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        // (1) the original is aside.
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        // (2) a foreign file appears at the target.
        std::fs::write(b.scratch.path("target"), b"foreign").unwrap();
        // (3) the publish failed and the abort removed the part file.
        for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .contains(".tauminus-part-")
            {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        // (4) a retry and a discard: neither deletes the original.
        let copy_job = job(&a, &b, "source", "target");
        let retry = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        let Err(SftpError::Server(why)) = &retry else {
            panic!("{retry:?}");
        };
        assert!(why.contains(".tauminus-old-"), "{why}");
        let discarded = b.sftp.discard(&TransferJob::Copy(copy_job)).await;
        assert!(discarded.is_err(), "{discarded:?}");
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"foreign");
        assert!(record.exists(), "the record stays");
    }

    #[tokio::test]
    async fn a_published_swap_whose_aside_deletion_was_cut_is_finished_once() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        // The state a cut after the publish leaves: the copy at the target,
        // the record saying so, the old file still aside.
        std::fs::copy(a.scratch.path("source"), b.scratch.path("target")).unwrap();
        let text = std::fs::read_to_string(&record)
            .unwrap()
            .replacen("moved", "published", 1);
        std::fs::write(&record, text).unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert!(!aside.exists(), "the old file went");
        assert_eq!(swap_files(&a), Vec::<std::path::PathBuf>::new());
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    /// Whether a swap record in the state folder holds a proof: the part
    /// file is final and the next step is the rename that publishes it.
    fn swap_has_proof(state: &Path) -> bool {
        std::fs::read_dir(state)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "swap"))
            .any(|e| {
                std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|text| text.lines().nth(2).map(|l| l != "-"))
                    .unwrap_or(false)
            })
    }

    /// Replaces a 0600 `target` on `b` with a copy whose record of the
    /// publish cannot be saved: the state folder turns read-only once the
    /// proof is recorded, before the rename. Returns the error, the file
    /// kept aside and the swap record, with the folder writable again.
    async fn published_unrecorded(
        a: &Setup,
        b: &Setup,
    ) -> Option<(String, std::path::PathBuf, std::path::PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let state = a.scratch.path("state");
        let copy_job = job(a, b, "source", "target");
        for _ in 0..30 {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            let side = state.clone();
            let watcher = tokio::spawn(async move {
                loop {
                    if swap_has_proof(&side) {
                        std::fs::set_permissions(&side, std::fs::Permissions::from_mode(0o500))
                            .unwrap();
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            });
            let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
            watcher.abort();
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
            let Err(SftpError::Server(why)) = result else {
                // The folder turned read-only too late: try again.
                continue;
            };
            let aside = aside_files(&b.scratch.0);
            let record = swap_files(a);
            assert_eq!((aside.len(), record.len()), (1, 1), "{why}");
            return Some((why, aside[0].clone(), record[0].clone()));
        }
        None
    }

    #[tokio::test]
    async fn a_published_copy_whose_record_cannot_be_saved_says_so_and_settles_later() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let Some((why, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        assert!(why.contains("no new transfer is needed"), "{why}");
        assert!(why.contains(".tauminus-old-"), "names the original: {why}");
        assert!(why.contains(".swap"), "names the record: {why}");
        assert!(why.contains("copy or cancel this transfer again"), "{why}");
        // The data is in place, and the original is kept.
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        // With the folder writable again, a discard settles it: the file at
        // the target is the one the swap published, bytes and attributes.
        b.sftp
            .discard(&TransferJob::Copy(job(&a, &b, "source", "target")))
            .await
            .unwrap();
        assert!(!aside.exists(), "the old file went");
        assert!(!record.exists(), "the record was cleared");
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await,
            "no new transfer was needed"
        );
    }

    /// Sets the time of `path`.
    fn set_time(path: &Path, modified: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// A retry and a discard both keep the original and the record, and
    /// say why.
    async fn both_keep_the_original(a: &Setup, b: &Setup, aside: &Path, record: &Path, what: &str) {
        let copy_job = job(a, b, "source", "target");
        let target = std::fs::read(b.scratch.path("target")).unwrap();
        let retry = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        assert!(
            matches!(&retry, Err(SftpError::Server(why)) if why.contains("cannot prove")),
            "{what}: retry {retry:?}"
        );
        assert_eq!(std::fs::read(aside).unwrap(), b"original", "{what}: retry");
        assert!(record.exists(), "{what}: retry keeps the record");
        let discarded = b.sftp.discard(&TransferJob::Copy(copy_job)).await;
        assert!(
            matches!(&discarded, Err(SftpError::Server(why)) if why.contains("cannot prove")),
            "{what}: discard {discarded:?}"
        );
        assert_eq!(
            std::fs::read(aside).unwrap(),
            b"original",
            "{what}: discard"
        );
        assert!(record.exists(), "{what}: discard keeps the record");
        assert_eq!(
            std::fs::read(b.scratch.path("target")).unwrap(),
            target,
            "{what}: the target is untouched"
        );
    }

    #[tokio::test]
    async fn the_published_bytes_with_a_wider_mode_never_get_the_original_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        // The bytes of the copy, every other attribute too, but 0640 where
        // the copy was 0600.
        let target = b.scratch.path("target");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600, "the copy kept the original's mode");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        both_keep_the_original(&a, &b, &aside, &record, "0640").await;
    }

    #[tokio::test]
    async fn the_published_bytes_with_another_time_never_get_the_original_deleted() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        let target = b.scratch.path("target");
        let time = std::fs::metadata(&target).unwrap().modified().unwrap();
        set_time(&target, time + Duration::from_secs(60));
        both_keep_the_original(&a, &b, &aside, &record, "mtime + 60 s").await;
    }

    #[tokio::test]
    async fn other_bytes_with_every_attribute_of_the_copy_never_get_the_original_deleted() {
        use std::io::{Seek, SeekFrom, Write};
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        // One byte flipped in place: same size, mode, owner; the time put back.
        let target = b.scratch.path("target");
        let time = std::fs::metadata(&target).unwrap().modified().unwrap();
        let byte = std::fs::read(&target).unwrap()[MIB / 2];
        let mut file = std::fs::File::options().write(true).open(&target).unwrap();
        file.seek(SeekFrom::Start((MIB / 2) as u64)).unwrap();
        file.write_all(&[byte ^ 0xff]).unwrap();
        drop(file);
        set_time(&target, time);
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            time
        );
        both_keep_the_original(&a, &b, &aside, &record, "one byte flipped").await;
    }

    /// What a hook does to the target while the recovery reads it back.
    #[derive(Clone, Copy, Debug)]
    enum DuringRead {
        /// The target turns 0640.
        Chmod,
        /// The path gets another file with the same bytes and time, 0640;
        /// the file read is renamed away untouched.
        PathReplaced,
        /// The file read turns 0640 and is renamed away; the path gets
        /// one with its bytes, time and old mode.
        ReadFileChanged,
    }

    fn put(path: &Path, bytes: &[u8], mode: u32, time: std::time::SystemTime) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        set_time(path, time);
    }

    /// A change to the target while the recovery reads it, made by the
    /// hook between the read and the checks after it, keeps the original
    /// for a retry and for a discard alike.
    async fn a_change_during_the_read_keeps_the_original(change: DuringRead) {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        let target = b.scratch.path("target");
        let away = b.scratch.path("target.away");
        let bytes = std::fs::read(&target).unwrap();
        let time = std::fs::metadata(&target).unwrap().modified().unwrap();
        let (armed, ran) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let _hook = {
            let (armed, ran) = (Arc::clone(&armed), Arc::clone(&ran));
            let (target, away, bytes) = (target.clone(), away.clone(), bytes.clone());
            tauminus_ssh::testing::after_verify_read(&b.remote("target"), move || {
                if !armed.swap(false, Ordering::SeqCst) {
                    return;
                }
                ran.fetch_add(1, Ordering::SeqCst);
                let narrow = std::fs::Permissions::from_mode(0o640);
                match change {
                    DuringRead::Chmod => std::fs::set_permissions(&target, narrow).unwrap(),
                    DuringRead::PathReplaced => {
                        std::fs::rename(&target, &away).unwrap();
                        put(&target, &bytes, 0o640, time);
                    }
                    DuringRead::ReadFileChanged => {
                        std::fs::set_permissions(&target, narrow).unwrap();
                        std::fs::rename(&target, &away).unwrap();
                        put(&target, &bytes, 0o600, time);
                    }
                }
            })
        };
        let copy_job = job(&a, &b, "source", "target");
        for step in ["retry", "discard"] {
            // The published file as it was, for each step.
            std::fs::remove_file(&away).ok();
            std::fs::remove_file(&target).unwrap();
            put(&target, &bytes, 0o600, time);
            armed.store(true, Ordering::SeqCst);
            let result = if step == "retry" {
                copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never())
                    .await
                    .map(drop)
            } else {
                b.sftp.discard(&TransferJob::Copy(copy_job.clone())).await
            };
            let what = format!("{change:?} {step}");
            assert_eq!(
                ran.load(Ordering::SeqCst),
                usize::from(step == "discard") + 1,
                "{what}: read"
            );
            assert!(
                matches!(&result, Err(SftpError::Server(why)) if why.contains("cannot prove")),
                "{what}: {result:?}"
            );
            assert_eq!(
                std::fs::read(&aside).unwrap(),
                b"original",
                "{what}: original"
            );
            assert!(record.exists(), "{what}: the record stays");
            assert_eq!(
                std::fs::read(&target).unwrap(),
                bytes,
                "{what}: target untouched"
            );
        }
    }

    #[tokio::test]
    async fn a_mode_change_while_the_copy_is_read_back_keeps_the_original() {
        a_change_during_the_read_keeps_the_original(DuringRead::Chmod).await;
    }

    #[tokio::test]
    async fn a_path_replaced_while_the_copy_is_read_back_keeps_the_original() {
        a_change_during_the_read_keeps_the_original(DuringRead::PathReplaced).await;
    }

    #[tokio::test]
    async fn a_read_file_changed_and_moved_away_keeps_the_original() {
        a_change_during_the_read_keeps_the_original(DuringRead::ReadFileChanged).await;
    }

    #[tokio::test]
    async fn a_long_file_name_still_probes_and_swaps() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let name = "n".repeat(224);
        std::fs::write(b.scratch.path(&name), b"old").unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", &name),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(
            sha256(&b.scratch.path(&name)).await,
            sha256(&a.scratch.path("source")).await
        );
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
        assert_eq!(swap_leftovers(&b.scratch.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_discard_removes_the_part_file_on_the_destination() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        let planned = TransferJob::Copy(copy_job);
        b.sftp.discard(&planned).await.unwrap();
        let parts = std::fs::read_dir(&b.scratch.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count();
        assert_eq!(parts, 0);
        assert_eq!(
            b.sftp.resume_plan(&planned).await.unwrap(),
            tauminus_domain::Start::Fresh
        );
    }
}

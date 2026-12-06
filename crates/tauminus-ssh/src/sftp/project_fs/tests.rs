// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Packet, Status, Version};
use russh_sftp::server::{self, Handler, StatusReply};
use tauminus_app::ports::{Admission, DecodedFileText, FileCodec, HostFs, SftpPort as _};
use tauminus_app::project_files::contract::run_project_fs_contract;
use tauminus_app::project_files::{
    CreateKind, ProjectFiles, ProjectFilesError, ProjectScope, WriteOptions,
};
use tauminus_domain::project_files::FileEncoding;
use tauminus_domain::{HostPath, HostRef};
use tokio::sync::Notify;

use super::stage_privacy::{REMOTE_OS_COMMAND, RemoteOs, framed_token, hex, parse_remote_os};
use super::*;
use crate::connection::ExecCapture;
use crate::sftp::POSIX_RENAME;

fn capture(stdout: &str) -> ExecCapture {
    ExecCapture {
        stdout: stdout.as_bytes().to_vec(),
        exit_status: Some(0),
        signaled: false,
    }
}

fn os_capture(os: &str) -> ExecCapture {
    capture(&format!(
        "__TAUMINUS_OS_BEGIN__\n{os}\n__TAUMINUS_OS_END__\n"
    ))
}

fn acl_capture(output: &str) -> ExecCapture {
    capture(&format!(
        "__TAUMINUS_PROBE_BEGIN__\n{output}\n__TAUMINUS_PROBE_END__\n"
    ))
}

#[test]
fn remote_os_requires_a_successful_unique_framed_result() {
    assert_eq!(parse_remote_os(&os_capture("Linux")), Ok(RemoteOs::Linux));
    assert_eq!(
        parse_remote_os(&capture(
            "profile output\n__TAUMINUS_OS_BEGIN__\r\nDarwin\r\n__TAUMINUS_OS_END__\r\nmore output\n"
        )),
        Ok(RemoteOs::Darwin)
    );
    for unexpected in ["FreeBSD", "", "Linux\nDarwin"] {
        assert!(parse_remote_os(&os_capture(unexpected)).is_err());
    }
    for unframed in [
        "Darwin",
        "__TAUMINUS_OS_BEGIN__\nLinux",
        "__TAUMINUS_OS_END__\n__TAUMINUS_OS_BEGIN__\nLinux",
        "__TAUMINUS_OS_BEGIN__\n__TAUMINUS_OS_BEGIN__\nLinux\n__TAUMINUS_OS_END__",
        "__TAUMINUS_OS_BEGIN__\nLinux\n__TAUMINUS_OS_END__\n__TAUMINUS_OS_END__",
    ] {
        assert!(parse_remote_os(&capture(unframed)).is_err());
    }
    let linux = os_capture("Linux");
    for invalid in [
        ExecCapture {
            exit_status: Some(1),
            ..linux.clone()
        },
        ExecCapture {
            exit_status: None,
            ..linux.clone()
        },
        ExecCapture {
            signaled: true,
            ..linux.clone()
        },
        ExecCapture {
            stdout: [linux.stdout.as_slice(), &[0xff]].concat(),
            ..linux
        },
    ] {
        assert!(parse_remote_os(&invalid).is_err());
    }
}

enum Probe {
    Os,
    Parent,
    Stage,
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_python_probes_read_actual_acls_and_the_stage_nonce() {
    use super::stage_privacy::acl_command;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use tokio::process::Command;

    async fn verdict(command: &str) -> String {
        let output = Command::new("/bin/sh")
            .args(["-c", command])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        framed_token(
            &ExecCapture {
                stdout: output.stdout,
                exit_status: output.status.code().and_then(|code| code.try_into().ok()),
                signaled: false,
            },
            "__TAUMINUS_PROBE_BEGIN__",
            "__TAUMINUS_PROBE_END__",
        )
        .unwrap()
        .into()
    }

    let mut random = [0_u8; 8];
    SysRng.try_fill_bytes(&mut random).unwrap();
    let parent = std::env::temp_dir().join(format!("tauminus-acl-{}", hex(&random)));
    std::fs::create_dir(&parent).unwrap();
    let path = parent.join("space ' \" $HOME \\ café !\n\n");
    let nonce = [0x87; 32];
    std::fs::write(&path, nonce).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = parent.join("link");
    symlink(&path, &link).unwrap();
    let missing = parent.join("missing");
    let parent_command = acl_command(RemoteOs::Linux, parent.to_str().unwrap(), None);
    let stage = |path: &std::path::Path, nonce: &[u8]| {
        acl_command(RemoteOs::Linux, path.to_str().unwrap(), Some(nonce))
    };

    assert_eq!(verdict(&parent_command).await, "OK_ABSENT");
    assert_eq!(verdict(&stage(&path, &nonce)).await, "OK_ABSENT");
    assert_probe_shell_quoting(&stage(&path, &nonce)).await;
    assert_eq!(verdict(&stage(&path, &[0; 32])).await, "ERR_MISMATCH");
    for path in [&link, &missing] {
        assert_eq!(verdict(&stage(path, &nonce)).await, "ERR_LOOKUP");
    }
    let fixture = Command::new("python3")
        .args([
            "-c",
            r#"
import errno, os, struct, sys
def acl(mask):
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *e) for e in
        [(1, 6, 0xffffffff), (2, 4, 65534), (4, 0, 0xffffffff),
         (16, mask, 0xffffffff), (32, 0, 0xffffffff)])
try:
    os.setxattr(sys.argv[1], "system.posix_acl_default", acl(4))
    os.setxattr(sys.argv[2], "system.posix_acl_access", acl(0))
except OSError as e:
    if e.errno in (errno.EOPNOTSUPP, errno.ENOSYS):
        sys.exit(77)
    raise
"#,
        ])
        .arg(&parent)
        .arg(&path)
        .output()
        .await
        .unwrap();
    if fixture.status.code() != Some(77) {
        assert!(
            fixture.status.success(),
            "{}",
            String::from_utf8_lossy(&fixture.stderr)
        );
        assert_eq!(verdict(&parent_command).await, "ERR_HAS_ACL");
        assert_eq!(verdict(&stage(&path, &nonce)).await, "ERR_HAS_ACL");
    }
    std::fs::remove_dir_all(parent).unwrap();
}

#[cfg(target_os = "linux")]
async fn assert_probe_shell_quoting(command: &str) {
    use tokio::process::Command;
    for (shell, flags) in [
        ("bash", &[][..]),
        ("fish", &["--no-config"][..]),
        ("tcsh", &["-f"][..]),
        ("zsh", &["-f"][..]),
    ] {
        match Command::new(shell)
            .args(flags)
            .args(["-c", command])
            .output()
            .await
        {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "{shell}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(output.stdout, acl_capture("OK_ABSENT").stdout);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not run {shell}: {error}"),
        }
    }
}

struct ScriptedExec {
    replies: std::sync::Mutex<VecDeque<(Probe, Result<ExecCapture, String>)>>,
}

impl ScriptedExec {
    fn new(replies: impl IntoIterator<Item = (Probe, Result<ExecCapture, String>)>) -> Arc<Self> {
        Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into_iter().collect()),
        })
    }

    fn remaining(&self) -> usize {
        self.replies.lock().unwrap().len()
    }
}

impl StageExec for ScriptedExec {
    fn exec<'a>(&'a self, command: &'a str) -> BoxFuture<'a, Result<ExecCapture, String>> {
        Box::pin(async move {
            let (probe, reply) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected exec probe");
            match probe {
                Probe::Os => assert_eq!(command, REMOTE_OS_COMMAND),
                Probe::Parent => assert_eq!(
                    command.split_whitespace().rev().take(2).collect::<Vec<_>>(),
                    [hex(b"/project").as_str(), "parent"]
                ),
                Probe::Stage => {
                    let mut args = command.split_whitespace().rev();
                    let nonce = args.next().unwrap();
                    assert_eq!(nonce.len(), 64);
                    assert!(
                        nonce
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    );
                    assert!(
                        args.next()
                            .unwrap()
                            .starts_with(&hex(b"/project/.original.tauminus-save-"))
                    );
                    assert_eq!(args.next(), Some("stage"));
                }
            }
            reply
        })
    }
}

struct LinuxExec;

impl StageExec for LinuxExec {
    fn exec<'a>(&'a self, command: &'a str) -> BoxFuture<'a, Result<ExecCapture, String>> {
        Box::pin(async move {
            Ok(if command == REMOTE_OS_COMMAND {
                os_capture("Linux")
            } else {
                acl_capture("OK_ABSENT")
            })
        })
    }
}

#[tokio::test]
async fn macos_inheritable_acl_blocks_both_stages_before_create() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
    ]);
    refused_project_stages(Some(&exec), 0, 3).await;
}

#[tokio::test]
async fn macos_non_inheritable_acl_allows_save_and_copy() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("OK_ABSENT"))),
    ]);
    let (fs, files) = acl_project(acl_peer(), Some(&exec)).await;
    files
        .write(&scope(), "original", "saved", replace_options())
        .await
        .unwrap();
    assert_eq!(read_file(&fs, "/project/original").await, b"saved");
    files
        .copy(&scope(), "source", "original", true)
        .await
        .unwrap();
    assert_eq!(read_file(&fs, "/project/original").await, b"source bytes");
    assert_eq!(exec.remaining(), 0);
}

#[tokio::test]
async fn macos_acl_inherited_at_create_removes_the_stage_before_user_write() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("ERR_HAS_ACL"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("ERR_HAS_ACL"))),
    ]);
    refused_project_stages(Some(&exec), 2, 5).await;
}

#[tokio::test]
async fn macos_unverified_stage_cleanup_never_writes_a_token() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
    ]);
    let mut peer = acl_peer();
    peer.failure = Some(PeerFailure::StagePreWriteFstat);
    let writes = Arc::clone(&peer.writes);
    let (fs, files) = acl_project(peer, Some(&exec)).await;

    let write = files
        .write(&scope(), "original", "saved", replace_options())
        .await;
    assert!(
        matches!(&write, Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
        if reason.contains("staged file may remain")),
        "{write:?}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let entries = fs.list("/project").await.unwrap();
    let stage = entries
        .iter()
        .find(|entry| entry.name.contains(".tauminus-save-"))
        .unwrap();
    assert_eq!(
        fs.lstat(&format!("/project/{}", stage.name))
            .await
            .unwrap()
            .known_size,
        Some(0)
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn unavailable_or_unknown_remote_os_blocks_staging_but_keeps_reads() {
    refused_project_stages(None, 0, 0).await;
    for reply in [Err("exec refused".into()), Ok(os_capture("FreeBSD"))] {
        let exec = ScriptedExec::new([(Probe::Os, reply.clone()), (Probe::Os, reply)]);
        refused_project_stages(Some(&exec), 0, 2).await;
    }
}

fn acl_peer() -> Peer {
    let mut peer = Peer::new(true, false);
    peer.original();
    let mut source = Node::new(0o100_600);
    source.data = b"source bytes".to_vec();
    peer.files.insert("/project/source".into(), source);
    peer
}

async fn acl_project(
    peer: Peer,
    exec: Option<&Arc<ScriptedExec>>,
) -> (Arc<SftpProjectFs>, ProjectFiles) {
    let nonce_expected = Arc::clone(&peer.nonce_expected);
    let sftp = connect_sftp(peer).await;
    let fs = Arc::new(match exec {
        Some(exec) => {
            SftpProjectFs::open(
                sftp,
                false,
                Some(Arc::new(PeerExec {
                    exec: exec.clone(),
                    nonce_expected,
                })),
            )
            .await
        }
        None => SftpProjectFs::new(sftp),
    });
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));
    (fs, project)
}

async fn refused_project_stages(
    exec: Option<&Arc<ScriptedExec>>,
    expected_creates: usize,
    initial_probes: usize,
) {
    let peer = acl_peer();
    let creates = Arc::clone(&peer.creates);
    let writes = Arc::clone(&peer.writes);
    let removes = Arc::clone(&peer.remove_calls);
    let (fs, files) = acl_project(peer, exec).await;
    let bound = fs.clone().bind_root("/project").await.unwrap();
    assert_eq!(
        bound.canonicalize("/project/original").await.unwrap(),
        "/project/original"
    );
    assert_eq!(
        bound.stat("/project/original").await.unwrap().known_size,
        Some(14)
    );
    assert_eq!(
        bound.lstat("/project/original").await.unwrap().known_size,
        Some(14)
    );
    bound.probe_writable("/project/original").await.unwrap();
    assert!(
        bound
            .list("/project")
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.name == "original")
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    assert_eq!(exec.map_or(0, |exec| exec.remaining()), initial_probes);

    let write = files
        .write(&scope(), "original", "saved", replace_options())
        .await;
    assert!(
        matches!(
            write,
            Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
        ),
        "{write:?}"
    );
    let copy = files.copy(&scope(), "source", "original", true).await;
    assert!(
        matches!(
            copy,
            Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
        ),
        "{copy:?}"
    );
    assert_eq!(exec.map_or(0, |exec| exec.remaining()), 0);
    assert_eq!(creates.load(Ordering::SeqCst), expected_creates);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(removes.load(Ordering::SeqCst), expected_creates);
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    assert!(
        bound
            .list("/project")
            .await
            .unwrap()
            .iter()
            .all(|entry| !entry.name.contains(".tauminus-save-"))
    );
}

#[tokio::test]
async fn linux_stage_refuses_to_send_data_if_handle_fstat_fails() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::StagePreWriteFstat);
    let writes = Arc::clone(&peer.writes);
    let fs = connect(peer).await;
    assert!(matches!(
        fs.write_staged("/project/staged", b"private contents", Some(0o600))
            .await,
        Err(FsError::CannotReplace { .. })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn linux_stage_with_bad_initial_mode_refuses_every_write() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::StageBadInitialMode);
    let writes = Arc::clone(&peer.writes);
    let nonces = Arc::clone(&peer.nonce_writes);
    let fs = connect(peer).await;
    assert!(matches!(
        fs.write_staged("/project/staged", b"private", Some(0o644))
            .await,
        Err(FsError::CannotReplace { .. })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(nonces.load(Ordering::SeqCst), 0);
    assert!(matches!(
        fs.lstat("/project/staged").await,
        Err(FsError::NotFound(_))
    ));
}

#[tokio::test]
async fn linux_default_acl_blocks_group_modes_and_allows_private_modes() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Linux"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
    ]);
    refused_project_stages(Some(&exec), 0, 3).await;

    let exec = ScriptedExec::new([(Probe::Os, Ok(os_capture("Linux")))]);
    let mut peer = acl_peer();
    peer.original().attrs.permissions = Some(0o100_600);
    let nonce_writes = Arc::clone(&peer.nonce_writes);
    let (fs, files) = acl_project(peer, Some(&exec)).await;
    files
        .write(&scope(), "original", "private", replace_options())
        .await
        .unwrap();
    assert_eq!(read_file(&fs, "/project/original").await, b"private");
    assert_eq!(nonce_writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn linux_other_mode_bits_trigger_the_parent_acl_check_for_save_and_copy() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Linux"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
        (Probe::Parent, Ok(acl_capture("ERR_HAS_ACL"))),
    ]);
    let mut peer = acl_peer();
    peer.original().attrs.permissions = Some(0o100_604);
    let creates = Arc::clone(&peer.creates);
    let writes = Arc::clone(&peer.writes);
    let (fs, files) = acl_project(peer, Some(&exec)).await;
    assert!(matches!(
        files
            .write(&scope(), "original", "new", replace_options())
            .await,
        Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
    ));
    assert!(matches!(
        files.copy(&scope(), "source", "original", true).await,
        Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
    ));
    assert_eq!(exec.remaining(), 0);
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn failed_nonce_write_removes_the_verified_empty_or_partial_stage() {
    for accepted in [0, 16] {
        let exec = ScriptedExec::new([
            (Probe::Os, Ok(os_capture("Darwin"))),
            (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        ]);
        assert_failed_nonce_setup(&exec, PeerFailure::NonceWrite(accepted)).await;
    }
}

#[tokio::test]
async fn lost_truncate_reply_removes_the_verified_empty_stage() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("OK_ABSENT"))),
    ]);
    assert_failed_nonce_setup(&exec, PeerFailure::NonceTruncate).await;
}

async fn assert_failed_nonce_setup(exec: &Arc<ScriptedExec>, failure: PeerFailure) {
    let mut peer = acl_peer();
    peer.failure = Some(failure);
    let writes = Arc::clone(&peer.writes);
    let nonces = Arc::clone(&peer.nonce_writes);
    let removes = Arc::clone(&peer.remove_calls);
    let (fs, files) = acl_project(peer, Some(exec)).await;
    let result = files
        .write(&scope(), "original", "private", replace_options())
        .await;
    assert!(
        matches!(&result, Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
        if !reason.contains("staged file may remain")),
        "{result:?}"
    );
    assert_eq!(exec.remaining(), 0);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(nonces.load(Ordering::SeqCst), 1);
    assert_eq!(removes.load(Ordering::SeqCst), 1);
    assert!(
        fs.list("/project")
            .await
            .unwrap()
            .iter()
            .all(|entry| !entry.name.contains(".tauminus-save-"))
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn generic_rollback_reopen_failure_still_removes_the_verified_stage() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::RenameRollbackReopenFailure);
    let removes = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let stage = fs
        .write_staged("/project/staged", b"saved", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_no_replace("/project/new")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("could not open stage for permission rollback")
            && error.contains("permissions may remain widened"),
        "{error}"
    );
    assert_eq!(removes.load(Ordering::SeqCst), 1);
    assert!(matches!(
        fs.lstat("/project/staged").await,
        Err(FsError::NotFound(_))
    ));
}

#[tokio::test]
async fn linux_inheritance_race_and_darwin_lookup_errors_block_user_writes() {
    for (os, verdict) in [("Linux", "ERR_HAS_ACL"), ("Darwin", "ERR_LOOKUP")] {
        let exec = ScriptedExec::new([
            (Probe::Os, Ok(os_capture(os))),
            (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
            (Probe::Stage, Ok(acl_capture(verdict))),
            (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
            (Probe::Stage, Ok(acl_capture(verdict))),
        ]);
        refused_project_stages(Some(&exec), 2, 5).await;
    }
}

#[tokio::test]
async fn darwin_stage_nonce_mismatch_preserves_a_foreign_file_with_matching_metadata() {
    let exec = ScriptedExec::new([
        (Probe::Os, Ok(os_capture("Darwin"))),
        (Probe::Parent, Ok(acl_capture("OK_ABSENT"))),
        (Probe::Stage, Ok(acl_capture("ERR_MISMATCH"))),
    ]);
    let mut peer = acl_peer();
    peer.failure = Some(PeerFailure::StageProbeSwap);
    let writes = Arc::clone(&peer.writes);
    let nonce_writes = Arc::clone(&peer.nonce_writes);
    let (fs, files) = acl_project(peer, Some(&exec)).await;
    let result = files
        .write(&scope(), "original", "sensitive", replace_options())
        .await;
    assert!(matches!(
        result,
        Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(nonce_writes.load(Ordering::SeqCst), 1);
    let stage = fs
        .list("/project")
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.name.contains(".tauminus-save-"))
        .unwrap();
    assert_eq!(
        read_file(&fs, &format!("/project/{}", stage.name)).await,
        [b'x'; 32]
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn no_replace_rename_keeps_a_destination_that_appears_during_publication() {
    let mut peer = acl_peer();
    peer.failure = Some(PeerFailure::DestinationAppears);
    let fs = connect(peer).await;
    let stage = fs
        .write_staged("/project/staged", b"private", None)
        .await
        .unwrap();
    assert!(matches!(
        stage.publish_no_replace("/project/new").await,
        Err(FsError::AlreadyExists(_))
    ));
    assert_eq!(
        read_file(&fs, "/project/new").await,
        b"existing destination"
    );
    assert!(matches!(
        fs.lstat("/project/staged").await,
        Err(FsError::NotFound(_))
    ));
}

#[tokio::test]
async fn publish_refuses_permissions_tightened_after_staging() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let target = "/project/original";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    fs.sftp
        .raw
        .setstat(
            target,
            FileAttributes {
                permissions: Some(0o600),
                ..FileAttributes::default()
            },
        )
        .await
        .unwrap();

    let result = stage
        .publish_replace(
            target,
            PublishTarget {
                kind: EntryKind::File,
                mode: Some(0o644),
            },
        )
        .await;
    assert!(
        matches!(result, Err(FsError::CannotReplace { .. })),
        "{result:?}"
    );
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(fs.lstat(target).await.unwrap().entry.mode, Some(0o600));
    assert_eq!(read_file(&fs, target).await, b"original bytes");
}

#[tokio::test(start_paused = true)]
async fn sftp_filesystem_reports_idle_channel_eof() {
    let (client, server) = tokio::io::duplex(1024);
    let peer = tokio::spawn(crate::sftp::idle_test_peer(server));
    let fs = SftpProjectFs::new(Sftp::from_stream(client, None).await.unwrap());
    // Keep the observation independent of filesystem requests.
    peer.abort();
    let _ = peer.await;
    tokio::time::timeout(std::time::Duration::from_secs(1), fs.closed())
        .await
        .expect("idle SFTP filesystem did not report EOF");
    assert!(!fs.is_open());
}

#[tokio::test]
async fn copy_refuses_permissions_tightened_during_staging() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.files
        .insert("/project/source".into(), Node::new(0o100_600));
    peer.files.get_mut("/project/source").unwrap().data = b"source bytes".to_vec();
    peer.tighten_on_write = Some("/project/original");
    let mode_changes = Arc::clone(&peer.mode_changes);
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));

    let result = project.copy(&scope(), "source", "original", true).await;
    assert!(
        matches!(
            result,
            Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(
        fs.lstat("/project/original").await.unwrap().entry.mode,
        Some(0o600)
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    assert!(mode_changes.lock().unwrap().is_empty());
    assert!(
        fs.list("/project")
            .await
            .unwrap()
            .iter()
            .all(|entry| !entry.name.contains(".tauminus-save-"))
    );
}

#[tokio::test]
async fn disconnected_status_invalidates_the_open_sftp_stream() {
    for status in [StatusCode::NoConnection, StatusCode::ConnectionLost] {
        let mut peer = Peer::new(true, false);
        peer.lstat_status = Some(status);
        let fs = connect(peer).await;
        assert!(fs.is_open());
        assert!(matches!(
            fs.lstat("/project").await,
            Err(FsError::Disconnected(_))
        ));
        assert!(!fs.is_open());
    }
}

#[tokio::test]
async fn shared_project_fs_contract() {
    let fs = connect(Peer::new(true, true)).await;
    let root = HostPath::parse(OsFamily::Posix, "/project").unwrap();
    run_project_fs_contract(Arc::new(fs), root, Some("outside-link")).await;
}

#[tokio::test]
async fn confirmed_posix_family_keeps_a_drive_like_project_path() {
    let mut peer = Peer::new(true, false);
    peer.files.insert("/home/ops".into(), Node::new(0o040_755));
    peer.files.insert("/C:/work".into(), Node::new(0o040_755));
    peer.files
        .insert("/C:/work/notes.txt".into(), Node::new(0o100_644));
    let fs = SftpProjectFs::open(connect_sftp(peer).await, false, None).await;
    assert_eq!(fs.family(), OsFamily::Posix);
    let fs = Arc::new(fs).bind_root("/C:/work").await.unwrap();
    assert_eq!(fs.family(), OsFamily::Posix);
    let entries = fs.list("/C:/work").await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "notes.txt");
}

#[tokio::test]
async fn windows_project_operations_refuse_directory_junctions_before_any_request() {
    let peer = Peer::windows();
    let requests = Arc::clone(&peer.requests);
    let fs = Arc::new(SftpProjectFs::open(connect_sftp(peer).await, false, None).await);
    assert_eq!(fs.family(), OsFamily::Windows);
    assert_eq!(requests.lock().unwrap().as_slice(), &["realpath"]);
    requests.lock().unwrap().clear();
    let project = ProjectFiles::new(Arc::new(Files(fs)), Arc::new(Utf8));

    for root in [r"C:\work\reports", r"C:\"] {
        let scope = windows_scope(root);
        let junction = r"C:\work\reports\outward-junction";
        let secret = r"C:\work\reports\outward-junction\secret.txt";
        let new = r"C:\work\reports\outward-junction\new.txt";
        assert_windows_project_unsupported(project.read(&scope, secret, None).await);
        assert_windows_project_unsupported(project.list(&scope, junction).await);
        assert_windows_project_unsupported(project.stat(&scope, secret).await);
        assert_windows_project_unsupported(project.create(&scope, new, CreateKind::File).await);
        assert_windows_project_unsupported(project.create(&scope, new, CreateKind::Dir).await);
        assert_windows_project_unsupported(
            project
                .write(&scope, secret, "replacement", replace_options())
                .await,
        );
        assert_windows_project_unsupported(project.copy(&scope, secret, new, false).await);
        assert_windows_project_unsupported(project.rename(&scope, secret, new, false).await);
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_writes_and_copies_refuse_to_stage_in_a_shared_folder() {
    let mut peer = Peer::windows();
    // Win32 SFTP reports mode bits without exposing the private file's DACL.
    let mut private = Node::new(0o100_666);
    private.data = b"original bytes".to_vec();
    let mut source = Node::new(0o100_666);
    source.data = b"source bytes".to_vec();
    let wire_private = "/C:/work/reports/private.txt";
    peer.files.insert(wire_private.into(), private);
    peer.files
        .insert("/C:/work/reports/source.txt".into(), source);

    let requests = Arc::clone(&peer.requests);
    let fs = Arc::new(SftpProjectFs::open(connect_sftp(peer).await, false, None).await);
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));
    let scope = windows_scope(r"C:\work\reports");
    let private = r"C:\work\reports\private.txt";
    let source = r"C:\work\reports\source.txt";
    let stage = r"C:\work\reports\staged";

    assert_windows_project_unsupported(
        project
            .write(&scope, private, "replacement", replace_options())
            .await,
    );
    assert_windows_project_unsupported(project.copy(&scope, source, private, true).await);
    assert_windows_unsupported(fs.write_staged(stage, b"replacement", Some(0o600)).await);
    assert_windows_unsupported(fs.copy_to_staged(source, stage, Some(0o600)).await);
    assert_eq!(requests.lock().unwrap().as_slice(), &["realpath"]);

    // Inspect the peer through the underlying SFTP session after checking the request log.
    let entries = fs
        .sftp
        .list_dir("/C:/work/reports")
        .await
        .unwrap_or_else(|_| panic!("could not inspect the Windows peer's project directory"));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .count(),
        2
    );
    let handle = fs
        .sftp
        .raw
        .open(wire_private, OpenFlags::READ, FileAttributes::default())
        .await
        .unwrap();
    let bytes = fs
        .read_chunks(wire_private, &handle.handle, 0, 14)
        .await
        .unwrap();
    fs.close(wire_private, handle.handle).await.unwrap();
    assert_eq!(bytes, b"original bytes");
}

#[tokio::test]
async fn detected_windows_refuses_unbound_project_filesystem_calls() {
    let peer = Peer::windows();
    let requests = Arc::clone(&peer.requests);
    let fs = SftpProjectFs::open(connect_sftp(peer).await, false, None).await;
    let dir = r"C:\work\reports";
    let file = r"C:\work\reports\outward-junction\secret.txt";
    let new = r"C:\work\reports\new.txt";
    assert_windows_unsupported(fs.canonicalize(dir).await);
    assert_windows_unsupported(fs.stat(file).await);
    assert_windows_unsupported(fs.lstat(file).await);
    assert_windows_unsupported(fs.list(dir).await);
    assert_windows_unsupported(fs.open_read(file).await);
    assert_windows_unsupported(fs.probe_writable(file).await);
    assert_windows_unsupported(fs.rename_no_replace(file, new).await);
    assert_windows_unsupported(fs.rename_replace(file, new).await);
    assert_windows_unsupported(fs.mkdir(new).await);
    assert_windows_unsupported(fs.create_empty_file(new).await);
    assert_eq!(requests.lock().unwrap().as_slice(), &["realpath"]);
}

#[tokio::test]
async fn unprobed_windows_root_is_refused_without_requests() {
    let peer = Peer::windows();
    let requests = Arc::clone(&peer.requests);
    let fs = Arc::new(connect(peer).await);
    for root in [r"C:\work\reports", r"C:\"] {
        assert_windows_unsupported(fs.clone().bind_root(root).await);
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unprobed_root_resolving_to_a_windows_path_is_refused_after_realpath() {
    let mut peer = Peer::windows();
    peer.realpath_override = Some(("/work/reports", "/C:/work/reports"));
    let requests = Arc::clone(&peer.requests);
    let fs = Arc::new(connect(peer).await);
    assert_windows_unsupported(fs.bind_root("/work/reports").await);
    assert_eq!(requests.lock().unwrap().as_slice(), &["realpath"]);
}

fn windows_scope(root: &str) -> ProjectScope {
    ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Windows, root).unwrap(),
    }
}

fn replace_options() -> WriteOptions {
    WriteOptions {
        replace: true,
        ..WriteOptions::default()
    }
}

#[track_caller]
fn assert_windows_project_unsupported<T>(result: Result<T, ProjectFilesError>) {
    let error = result.err();
    assert!(
        matches!(error, Some(ProjectFilesError::Fs(FsError::Unsupported(_)))),
        "{error:?}"
    );
}

#[track_caller]
fn assert_windows_unsupported<T>(result: Result<T, FsError>) {
    let error = result.err();
    assert!(matches!(error, Some(FsError::Unsupported(_))), "{error:?}");
}

#[tokio::test]
async fn acknowledged_empty_create_succeeds_when_close_fails() {
    let mut peer = Peer::new(true, false);
    let failed_closes = Arc::new(AtomicUsize::new(0));
    peer.failed_closes = Some(Arc::clone(&failed_closes));
    let fs = connect(peer).await;
    let path = "/project/created.txt";

    fs.create_empty_file(path).await.unwrap();

    assert_eq!(failed_closes.load(Ordering::Relaxed), 1);
    let created = fs.lstat(path).await.unwrap();
    assert_eq!(created.entry.kind, EntryKind::File);
    assert_eq!(created.known_size, Some(0));
}

#[tokio::test]
async fn missing_posix_rename_keeps_original_and_project_write_cleans_stage() {
    let mut peer = Peer::new(false, false);
    peer.original();
    let fs = Arc::new(connect(peer).await);
    let scope = ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/project").unwrap(),
    };
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));
    assert!(matches!(
        project.write(&scope, "original", "replacement", WriteOptions { replace: true, ..WriteOptions::default() }).await,
        Err(ProjectFilesError::Fs(FsError::CannotReplace { path, reason }))
            if path == "/project/original" && reason == "server does not support posix-rename@openssh.com"
    ));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    let names: Vec<_> = fs
        .list("/project")
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names.len(), 2);
    assert!(!names.iter().any(|name| name.contains(".tauminus-save-")));
}

#[tokio::test]
async fn replace_refuses_different_owner_or_group() {
    for (uid, gid) in [(1002, 1001), (1000, 1002)] {
        let mut peer = Peer::new(true, false);
        let original = peer.original();
        original.attrs.uid = Some(uid);
        original.attrs.gid = Some(gid);
        let fs = connect(peer).await;
        let _stage = fs
            .write_staged("/project/staged", b"new", Some(0o4640))
            .await
            .unwrap();
        assert!(matches!(
            fs.rename_replace("/project/staged", "/project/original").await,
            Err(FsError::CannotReplace { path, reason })
                if path == "/project/original" && reason == "owner or group differs or is unavailable"
        ));
        assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
        assert_eq!(read_file(&fs, "/project/staged").await, b"new");
    }
}

#[tokio::test]
async fn staged_identity_change_refuses_publication_of_write_or_copy() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let target = "/project/original";
    let staged = "/project/staged";
    for copy in [false, true] {
        let stage = if copy {
            fs.copy_to_staged(target, staged, Some(0o644))
                .await
                .unwrap()
        } else {
            fs.write_staged(staged, b"staged", Some(0o644))
                .await
                .unwrap()
        };
        assert_eq!(read_file(&fs, target).await, b"original bytes");
        fs.sftp
            .raw
            .rename(staged, "/project/retired")
            .await
            .unwrap();
        let foreign = fs
            .write_staged(staged, b"foreign file", Some(0o644))
            .await
            .unwrap();
        assert!(matches!(
            stage
                .publish_replace(
                    target,
                    PublishTarget {
                        kind: EntryKind::File,
                        mode: Some(0o644)
                    }
                )
                .await,
            Err(FsError::CannotReplace { reason, .. })
                if reason.contains(&format!("staged file may remain at {staged}"))
        ));
        assert_eq!(read_file(&fs, target).await, b"original bytes");
        assert_eq!(read_file(&fs, staged).await, b"foreign file");
        foreign.discard().await.unwrap();
        fs.sftp.raw.remove("/project/retired").await.unwrap();
    }
}

#[tokio::test]
async fn replace_refuses_missing_owner_or_group() {
    for (uid, gid) in [(None, Some(1001)), (Some(1000), None)] {
        let mut peer = Peer::new(true, false);
        let original = peer.original();
        original.attrs.uid = uid;
        original.attrs.gid = gid;
        let fs = connect(peer).await;
        let staged = fs
            .write_staged("/project/staged", b"new", Some(0o644))
            .await
            .unwrap();
        let expected = PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        };
        assert!(matches!(
            staged.publish_replace("/project/original", expected).await,
            Err(FsError::CannotReplace { reason, .. }) if reason == "owner or group differs or is unavailable"
        ));
        assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    }
}

#[tokio::test]
async fn staged_writes_and_copies_sync_on_the_open_handle_when_advertised() {
    let peer = Peer::new(true, true);
    let syncs = Arc::clone(&peer.syncs);
    let fs = connect(peer).await;
    let source = "/project/source";
    let staged = fs
        .write_staged("/project/staged", b"contents", Some(0o640))
        .await
        .unwrap();
    assert_eq!(staged.stat().entry.mode, Some(0o600));
    assert_eq!(syncs.load(Ordering::Relaxed), 1);
    staged.publish_no_replace(source).await.unwrap();
    assert_eq!(fs.lstat(source).await.unwrap().entry.mode, Some(0o640));
    let stage = fs
        .copy_to_staged(source, "/project/staged", Some(0o7640))
        .await
        .unwrap();
    assert_eq!(stage.stat().entry.mode, Some(0o600));
    assert_eq!(
        fs.lstat("/project/staged").await.unwrap().entry.mode,
        Some(0o600)
    );
    assert_eq!(syncs.load(Ordering::Relaxed), 2);
    stage.publish_no_replace("/project/copy").await.unwrap();
    assert_eq!(
        fs.lstat("/project/copy").await.unwrap().entry.mode,
        Some(0o640)
    );
}

#[tokio::test]
async fn cleanup_uses_a_token_when_fstat_is_rejected_after_write_or_copy() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.failure = Some(PeerFailure::StageFstatPermanent);
    let fs = connect(peer).await;
    let stage = "/project/staged";
    let original = "/project/original";

    assert!(matches!(
        fs.write_staged(stage, b"bytes", Some(0o644)).await,
        Err(FsError::PermissionDenied(_))
    ));
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert!(matches!(
        fs.copy_to_staged(original, stage, Some(0o644)).await,
        Err(FsError::PermissionDenied(_))
    ));
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert_eq!(read_file(&fs, original).await, b"original bytes");
}

#[tokio::test]
async fn cleanup_reports_unverified_stage_and_preserves_foreign_file() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::StageFstatWithReplacement);
    let fs = connect(peer).await;
    let stage = "/project/staged";
    let Err(error) = fs.write_staged(stage, b"bytes", None).await else {
        panic!("expected FSTAT to fail");
    };

    assert!(matches!(error, FsError::PermissionDenied(_)));
    assert!(
        error
            .to_string()
            .contains(&format!("staged file may remain at {stage}")),
        "{error}"
    );
    assert_eq!(read_file(&fs, stage).await, b"other");
    assert_eq!(fs.lstat(stage).await.unwrap().entry.mode, Some(0o600));
}

#[tokio::test]
async fn cleanup_token_stays_on_the_open_file_when_the_path_is_replaced() {
    let stage = "/project/staged";
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::StageFstatWithMatchingReplacement);
    let remove_calls = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let content = [b'a'; 40];
    let Err(error) = fs.write_staged(stage, &content, None).await else {
        panic!("expected FSTAT to fail");
    };
    assert!(
        error
            .to_string()
            .contains(&format!("staged file may remain at {stage}")),
        "{error}"
    );
    let stat = fs.lstat(stage).await.unwrap();
    assert_eq!(stat.entry.mode, Some(0o600));
    assert_eq!(stat.entry.uid, Some(1000));
    assert_eq!(stat.entry.gid, Some(1001));
    assert_eq!(stat.entry.modified, Some(12));
    assert_eq!(read_file(&fs, stage).await, content);
    let retired = read_file(&fs, "/project/retired-stage").await;
    assert_eq!(retired.len(), content.len());
    assert_ne!(&retired[..32], &content[..32]);
    assert_eq!(&retired[32..], &content[32..]);
    assert_eq!(remove_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn cleanup_reports_the_stage_when_lstat_remove_or_the_write_fails() {
    let staged = "/project/staged";
    for failure in [
        PeerFailure::StageLstat,
        PeerFailure::StageRemove,
        PeerFailure::StageTokenWrite,
        PeerFailure::WriteWithoutFstat,
    ] {
        let mut peer = Peer::new(true, false);
        let expected_size = match failure {
            PeerFailure::WriteWithoutFstat => 0,
            PeerFailure::StageTokenWrite => 5,
            _ => 32,
        };
        peer.failure = Some(failure);
        let fs = connect(peer).await;
        let data = [b'a'; 5];
        let Err(error) = fs.write_staged(staged, &data, None).await else {
            panic!("expected staging to fail");
        };
        assert!(
            error
                .to_string()
                .contains(&format!("staged file may remain at {staged}")),
            "{error}"
        );
        // STAT is available even when LSTAT is denied.
        let stat = fs.stat(staged).await.unwrap();
        assert_eq!(stat.entry.mode, Some(0o600));
        assert_eq!(stat.known_size, Some(expected_size));
    }
}

#[tokio::test]
async fn cleanup_removes_partial_writes_and_copies_when_fstat_is_refused() {
    let mut peer = Peer::new(true, false);
    let data = vec![b'a'; 65];
    peer.original().data.clone_from(&data);
    peer.failure = Some(PeerFailure::PartialWrite);
    let mut fs = connect(peer).await;
    Arc::get_mut(&mut fs.sftp).unwrap().write_len = 64;
    let staged = "/project/staged";
    let original = "/project/original";
    assert!(fs.write_staged(staged, &data, None).await.is_err());
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert!(fs.copy_to_staged(original, staged, None).await.is_err());
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(read_file(&fs, original).await, data);
}

#[tokio::test]
async fn cleanup_removes_stage_when_the_first_write_fails_without_fstat() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::FirstWriteWithoutFstat);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    assert!(fs.write_staged(staged, b"data", None).await.is_err());
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
}

#[tokio::test]
async fn cleanup_removes_stage_when_the_failed_write_partially_extends_it() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::PartialWriteExtends);
    let extended_size = Arc::clone(&peer.extended_size);
    let mut fs = connect(peer).await;
    Arc::get_mut(&mut fs.sftp).unwrap().write_len = 64;
    let staged = "/project/staged";
    assert!(fs.write_staged(staged, &[b'a'; 96], None).await.is_err());
    assert_eq!(extended_size.load(Ordering::Relaxed), 80);
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
}

#[tokio::test]
async fn cleanup_preserves_a_replacement_after_permission_rollback() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::RenameRollbackWithReplacement);
    let remove_calls = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_no_replace("/project/new")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("staged file may remain at {staged}")),
        "{error}"
    );
    assert_eq!(remove_calls.load(Ordering::Relaxed), 0);
    let stat = fs.lstat(staged).await.unwrap();
    assert_eq!(stat.entry.mode, Some(0o640));
    assert_eq!(stat.entry.uid, Some(2000));
    assert_eq!(read_file(&fs, staged).await, b"foreign");
}

#[tokio::test]
async fn failed_publication_cleans_up_read_only_write_only_and_inaccessible_stages() {
    for (mode, copy) in [(0o444, false), (0o444, true), (0o200, false), (0, false)] {
        let mut peer = Peer::new(true, false);
        peer.failure = Some(PeerFailure::DestinationAppears);
        let mode_changes = Arc::clone(&peer.mode_changes);
        let source = "/project/source";
        let mut node = Node::new(0o100_444);
        node.data = b"source bytes".to_vec();
        peer.files.insert(source.into(), node);
        let fs = connect(peer).await;
        let staged = "/project/staged";
        let destination = "/project/new";
        let stage = if copy {
            fs.copy_to_staged(source, staged, Some(mode)).await.unwrap()
        } else {
            fs.write_staged(staged, b"replacement", Some(mode))
                .await
                .unwrap()
        };

        let result = stage.publish_no_replace(destination).await;
        assert!(
            matches!(result, Err(FsError::AlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(read_file(&fs, destination).await, b"existing destination");
        assert_eq!(fs.lstat(destination).await.unwrap().entry.mode, Some(0o640));
        assert!(
            matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))),
            "stage survived for mode {mode:o}, copy={copy}: {result:?}"
        );
        let expected_modes = if mode == 0 { &[0][..] } else { &[mode, 0o600] };
        assert_eq!(mode_changes.lock().unwrap().as_slice(), expected_modes);
    }
}

#[tokio::test]
async fn post_close_rollback_refuses_a_stage_swapped_before_open() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::RenameRollbackBeforeOpen);
    let remove_calls = Arc::clone(&peer.remove_calls);
    let mode_changes = Arc::clone(&peer.mode_changes);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();

    let error = stage
        .publish_no_replace("/project/new")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("staged file changed before permission rollback"),
        "{error}"
    );
    assert_eq!(*mode_changes.lock().unwrap(), [0o644]);
    assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fs.lstat(staged).await.unwrap().entry.mode, Some(0o640));
    assert_eq!(read_file(&fs, staged).await, b"foreign");
}

#[tokio::test(start_paused = true)]
async fn publish_refuses_destination_permissions_tightened_during_close() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let closing = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    peer.tighten_during_close = Some((Arc::clone(&closing), Arc::clone(&release)));
    let rename_calls = Arc::clone(&peer.rename_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let original = "/project/original";
    let stage = fs
        .write_staged(staged, b"replacement", Some(0o644))
        .await
        .unwrap();
    let mut publish = stage.publish_replace(
        original,
        PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        },
    );

    tokio::select! {
        () = closing.notified() => {}
        result = &mut publish => panic!("publish completed before the close reply: {result:?}"),
    }
    release.notify_one();
    let result = publish.await;
    assert!(
        matches!(result, Err(FsError::CannotReplace { .. })),
        "{result:?}"
    );
    assert_eq!(rename_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fs.lstat(original).await.unwrap().entry.mode, Some(0o600));
    assert_eq!(read_file(&fs, original).await, b"original bytes");
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
}

/// A guard that takes effect while the stage awaits its close reply, after
/// every earlier check passed: the last word, asked once that reply is in,
/// stops the rename and the staged file goes.
#[tokio::test(start_paused = true)]
async fn publish_asks_for_its_last_word_after_the_close_reply_and_replaces_nothing_when_refused() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let closing = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    peer.hold_close = Some((Arc::clone(&closing), Arc::clone(&release)));
    let rename_calls = Arc::clone(&peer.rename_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let original = "/project/original";
    let stage = fs
        .write_staged(staged, b"replacement", Some(0o644))
        .await
        .unwrap();
    let guarded = Arc::new(AtomicBool::new(false));
    let admit: Admission = {
        let guarded = Arc::clone(&guarded);
        Box::new(move || {
            if guarded.load(Ordering::SeqCst) {
                Err("guarded".into())
            } else {
                Ok(())
            }
        })
    };
    let mut publish = stage.publish_replace_if(
        original,
        PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        },
        Some(admit),
    );

    tokio::select! {
        () = closing.notified() => {}
        result = &mut publish => panic!("publish completed before the close reply: {result:?}"),
    }
    guarded.store(true, Ordering::SeqCst);
    release.notify_one();
    let result = publish.await;
    assert!(
        matches!(&result, Err(FsError::NotAdmitted(reason)) if reason == "guarded"),
        "{result:?}"
    );
    assert_eq!(rename_calls.load(Ordering::SeqCst), 0);
    assert_eq!(read_file(&fs, original).await, b"original bytes");
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
}

#[tokio::test]
async fn publish_renames_once_when_its_last_word_passes() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let rename_calls = Arc::clone(&peer.rename_calls);
    let fs = connect(peer).await;
    let stage = fs
        .write_staged("/project/staged", b"replacement", Some(0o644))
        .await
        .unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let admit: Admission = {
        let asked = Arc::clone(&asked);
        Box::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    };
    stage
        .publish_replace_if(
            "/project/original",
            PublishTarget {
                kind: EntryKind::File,
                mode: Some(0o644),
            },
            Some(admit),
        )
        .await
        .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(rename_calls.load(Ordering::SeqCst), 1);
    assert_eq!(read_file(&fs, "/project/original").await, b"replacement");
}

#[tokio::test]
async fn failed_rename_reports_failed_rollback_and_remove() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.failure = Some(PeerFailure::RenameRollbackRemove);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_replace(
            "/project/original",
            PublishTarget {
                kind: EntryKind::File,
                mode: Some(0o644),
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(staged)
            && error.contains("remove failed")
            && error.contains("rollback")
            && error.contains("permissions may remain widened"),
        "{error}"
    );
    assert_eq!(fs.lstat(staged).await.unwrap().entry.mode, Some(0o600));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn failed_rollback_and_unlink_report_both_errors_when_the_stage_stays_widened() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::RenameRollback);
    peer.deny_remove = true;
    let removes = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"saved", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_no_replace("/project/new")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(staged)
            && error.contains("remove failed")
            && error.contains("rollback failed"),
        "{error}"
    );
    assert_eq!(fs.lstat(staged).await.unwrap().entry.mode, Some(0o644));
    assert_eq!(removes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_rename_removes_verified_stage_when_rollback_fails() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::RenameRollback);
    let remove_calls = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_no_replace("/project/new")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("rollback") && error.contains(staged),
        "{error}"
    );
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(remove_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn staging_does_not_widen_a_foreign_file_swapped_in_before_fsetstat() {
    let mut peer = Peer::new(true, false);
    peer.failure = Some(PeerFailure::StageModeWithReplacement);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();

    let result = stage.publish_no_replace("/project/new").await;
    assert_eq!(fs.lstat(staged).await.unwrap().entry.mode, Some(0o640));
    assert_eq!(read_file(&fs, staged).await, b"foreign");
    assert_eq!(
        fs.lstat("/project/retired-stage").await.unwrap().entry.mode,
        Some(0o600)
    );
    assert!(
        matches!(result, Err(FsError::CannotReplace { .. })),
        "{result:?}"
    );
    assert!(matches!(
        fs.lstat("/project/new").await,
        Err(FsError::NotFound(_))
    ));
}

#[tokio::test]
async fn failed_rename_leaves_a_replacement_at_the_staged_path_untouched() {
    for replace in [false, true] {
        let mut peer = Peer::new(true, false);
        if replace {
            peer.original();
        }
        peer.failure = Some(PeerFailure::RenameWithReplacement);
        let mode_changes = Arc::clone(&peer.mode_changes);
        let fs = connect(peer).await;
        let staged = "/project/staged";
        let target = "/project/original";
        let stage = fs
            .write_staged(staged, b"staged", Some(0o644))
            .await
            .unwrap();
        let result = if replace {
            stage
                .publish_replace(
                    target,
                    PublishTarget {
                        kind: EntryKind::File,
                        mode: Some(0o644),
                    },
                )
                .await
        } else {
            stage.publish_no_replace(target).await
        };
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&format!("staged file may remain at {staged}")),
            "{error}"
        );
        assert_eq!(*mode_changes.lock().unwrap(), [0o644]);
        let stat = fs.lstat(staged).await.unwrap();
        assert_eq!(stat.entry.mode, Some(0o640));
        assert_eq!(stat.entry.uid, Some(2000));
        assert_eq!(read_file(&fs, staged).await, b"foreign");
        assert_eq!(
            fs.lstat("/project/retired-stage").await.unwrap().entry.mode,
            Some(0o644)
        );
    }
}

#[tokio::test]
async fn cleanup_removes_verified_stage_when_server_ignores_rollback() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.failure = Some(PeerFailure::RenameIgnoredRollback);
    let remove_calls = Arc::clone(&peer.remove_calls);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    let error = stage
        .publish_replace(
            "/project/original",
            PublishTarget {
                kind: EntryKind::File,
                mode: Some(0o644),
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(staged) && error.contains("permissions may remain widened"),
        "{error}"
    );
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(remove_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn cancelled_publish_reverts_the_mode_and_cleans_up_the_stage() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let applied = Arc::new(Notify::new());
    let release_ack = Arc::new(Notify::new());
    peer.pause_mode_change = Some((Arc::clone(&applied), Arc::clone(&release_ack)));
    let removed = Arc::clone(&peer.removed);
    let mode_changes = Arc::clone(&peer.mode_changes);
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    let mut publish = stage.publish_replace(
        "/project/original",
        PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        },
    );
    tokio::select! {
        () = applied.notified() => {}
        result = &mut publish => panic!("publish completed before FSETSTAT was acknowledged: {result:?}"),
    }
    drop(publish);
    release_ack.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(1), removed.notified())
        .await
        .unwrap();
    assert_eq!(*mode_changes.lock().unwrap(), [0o644, 0o600]);
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn failed_publish_restores_private_permissions_before_cleanup() {
    for replace in [false, true] {
        let mut peer = Peer::new(true, false);
        if replace {
            peer.original();
        }
        peer.failure = Some(PeerFailure::Rename);
        let mode_changes = Arc::clone(&peer.mode_changes);
        let fs = connect(peer).await;
        let staged = "/project/staged";
        let target = "/project/original";
        let stage = fs
            .write_staged(staged, b"staged", Some(0o644))
            .await
            .unwrap();
        let result = if replace {
            stage
                .publish_replace(
                    target,
                    PublishTarget {
                        kind: EntryKind::File,
                        mode: Some(0o644),
                    },
                )
                .await
        } else {
            stage.publish_no_replace(target).await
        };
        assert!(
            matches!(result, Err(FsError::PermissionDenied(_))),
            "{result:?}"
        );
        assert_eq!(*mode_changes.lock().unwrap(), [0o644, 0o600]);
        assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
        if replace {
            assert_eq!(read_file(&fs, target).await, b"original bytes");
        }
    }
}

#[tokio::test]
async fn failed_write_and_copy_close_and_remove_staged_files() {
    let mut peer = Peer::new(true, true);
    peer.original();
    peer.failure = Some(PeerFailure::Write);
    let fs = connect(peer).await;
    let stage = "/project/staged";
    assert!(fs.write_staged(stage, b"bytes", None).await.is_err());
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert!(
        fs.copy_to_staged("/project/original", stage, None)
            .await
            .is_err()
    );
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn a_deferred_close_error_prevents_both_kinds_of_publish() {
    for replace in [true, false] {
        let mut peer = Peer::new(true, false);
        peer.original();
        peer.failure = Some(PeerFailure::StageClose);
        let rename_calls = Arc::clone(&peer.rename_calls);
        let fs = connect(peer).await;
        let staged = "/project/staged";
        let original = "/project/original";
        let new = "/project/new";
        let stage = fs
            .write_staged(staged, b"replacement", Some(0o644))
            .await
            .unwrap();
        let result = if replace {
            stage
                .publish_replace(
                    original,
                    PublishTarget {
                        kind: EntryKind::File,
                        mode: Some(0o644),
                    },
                )
                .await
        } else {
            stage.publish_no_replace(new).await
        };
        assert!(result.is_err(), "{result:?}");
        assert_eq!(rename_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
        assert!(matches!(fs.lstat(new).await, Err(FsError::NotFound(_))));
        assert_eq!(fs.lstat(original).await.unwrap().entry.mode, Some(0o644));
        assert_eq!(read_file(&fs, original).await, b"original bytes");
    }
}

#[tokio::test]
async fn a_source_close_error_discards_the_unpublished_copy() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.failed_closes = Some(Arc::new(AtomicUsize::new(0)));
    let fs = connect(peer).await;
    let stage = "/project/staged";
    assert!(
        fs.copy_to_staged("/project/original", stage, None)
            .await
            .is_err()
    );
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
}

#[tokio::test(start_paused = true)]
async fn cancelling_after_rename_preserves_the_published_mode() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let applied = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let checked = Arc::new(Notify::new());
    peer.pause_rename = Some((Arc::clone(&applied), Arc::clone(&release)));
    peer.missing_stage_checked = Some(Arc::clone(&checked));
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let destination = "/project/original";
    let stage = fs
        .write_staged(staged, b"replacement", Some(0o644))
        .await
        .unwrap();
    let mut publish = stage.publish_replace(
        destination,
        PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        },
    );
    tokio::select! {
        () = applied.notified() => {}
        result = &mut publish => panic!("published before the rename reply: {result:?}"),
    }
    drop(publish);
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(1), checked.notified())
        .await
        .unwrap();
    assert_eq!(fs.lstat(destination).await.unwrap().entry.mode, Some(0o644));
    assert_eq!(read_file(&fs, destination).await, b"replacement");
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
}

#[tokio::test]
async fn listing_keeps_numeric_ids_and_names_and_maps_sftp_statuses() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let listing = fs.list("/project").await.unwrap();
    let entry = listing.iter().find(|e| e.name == "original").unwrap();
    assert_eq!((entry.uid, entry.gid), (Some(1000), Some(1001)));
    assert_eq!(
        (entry.owner.as_deref(), entry.group.as_deref()),
        (Some("editor"), Some("staff"))
    );
    assert!(matches!(
        fs.list("/missing").await,
        Err(FsError::NotFound(_))
    ));
    assert!(matches!(
        fs.list("/restricted").await,
        Err(FsError::PermissionDenied(_))
    ));
}

#[tokio::test]
async fn listing_preserves_permission_errors_regardless_of_eof_order() {
    for statuses in [
        [StatusCode::Eof, StatusCode::PermissionDenied],
        [StatusCode::PermissionDenied, StatusCode::Eof],
    ] {
        let mut peer = Peer::new(true, false);
        peer.readdir_statuses = statuses.into();
        let fs = connect(peer).await;
        let result = fs.list("/project").await;
        assert!(
            matches!(result, Err(FsError::PermissionDenied(_))),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn listing_drops_oversized_owner_and_group_labels() {
    let label = "a".repeat(129);
    let longname = format!("-rw------- 1 {label} {label}");
    let fs = connect_listing_peer(1, "", false, 0, false, &longname).await;
    let listing = fs.list("/project").await.unwrap();
    let [entry] = listing.as_slice() else {
        panic!("expected one entry")
    };
    assert_eq!((entry.uid, entry.gid), (Some(1000), Some(1001)));
    assert_eq!(
        (entry.owner.as_deref(), entry.group.as_deref()),
        (None, None)
    );
}

#[tokio::test]
async fn listing_bounds_retained_owner_and_group_bytes() {
    let label = "a".repeat(128);
    let longname = format!("-rw------- 1 {label} {label}");
    let count = 16_385;
    let fs = connect_listing_peer(count, "", false, 0, false, &longname).await;
    let listing = fs.list("/project").await.unwrap();
    assert_eq!(listing.len(), count);
    let retained: usize = listing
        .iter()
        .map(|entry| {
            assert_eq!((entry.uid, entry.gid), (Some(1000), Some(1001)));
            entry.owner.as_ref().map_or(0, String::len)
                + entry.group.as_ref().map_or(0, String::len)
        })
        .sum();
    assert_eq!(retained, 4 * 1024 * 1024);
}

#[tokio::test]
async fn listing_counts_invalid_utf8_names_toward_entry_limit() {
    let fs = connect_listing_peer(3, "", true, 0, false, "").await;
    assert_eq!(fs.list("/project").await.unwrap(), [] as [RemoteEntry; 0]);

    let fs = connect_listing_peer(100_001, "", true, 0, false, "").await;
    assert!(matches!(
        fs.list("/project").await,
        Err(FsError::TooManyEntries(100_000))
    ));
}

#[tokio::test]
async fn listing_counts_invalid_utf8_names_toward_byte_limit() {
    // Each name has a one-byte invalid marker and five digits before the padding.
    let padding = "a".repeat(1018);
    let fs = connect_listing_peer(32 * 1024, &padding, true, 0, false, "").await;
    assert_eq!(fs.list("/project").await.unwrap(), [] as [RemoteEntry; 0]);
    let fs = connect_listing_peer(32 * 1024, &padding, true, 0, true, "").await;
    assert!(matches!(
        fs.list("/project").await,
        Err(FsError::TooManyEntries(100_000))
    ));
}

#[tokio::test]
async fn listing_exempts_only_one_dot_and_dotdot_at_entry_limit() {
    let fs = connect_listing_peer(100_000, "", false, 1, false, "").await;
    assert_eq!(fs.list("/project").await.unwrap().len(), 100_000);

    let fs = connect_listing_peer(100_000, "", false, 2, false, "").await;
    assert!(matches!(
        fs.list("/project").await,
        Err(FsError::TooManyEntries(100_000))
    ));
}

#[tokio::test]
async fn partial_listing_returns_entries_up_to_the_wire_caps() {
    let fs = connect_listing_peer(100_001, "", false, 0, false, "").await;
    let (entries, complete) = fs.sftp.list_partial("/project").await.unwrap();
    assert_eq!(entries.len(), 100_000);
    assert!(!complete);

    let padding = "a".repeat(1018);
    let fs = connect_listing_peer(32 * 1024, &padding, true, 0, true, "").await;
    let (entries, complete) = fs.sftp.list_partial("/project").await.unwrap();
    assert_eq!(entries, [] as [RemoteEntry; 0]);
    assert!(!complete);
}

async fn connect_listing_peer(
    count: usize,
    padding: &str,
    invalid_utf8: bool,
    dots: usize,
    extra_last_byte: bool,
    longname: &str,
) -> SftpProjectFs {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let padding = padding.to_owned();
    let longname = longname.to_owned();
    let (client, mut server) = tokio::io::duplex(128 * 1024);
    tokio::spawn(async move {
        let mut index = 0;
        let mut dots = dots;
        while let Ok(len) = server.read_u32().await {
            let mut request = vec![0; len as usize];
            server.read_exact(&mut request).await.unwrap();
            let request = Packet::try_from(&mut bytes::Bytes::from(request)).unwrap();
            let mut invalid_names = false;
            let reply = match request {
                Packet::Init(_) => Packet::Version(Version::new()),
                Packet::OpenDir(request) => Packet::Handle(Handle {
                    id: request.id,
                    handle: "listing".into(),
                }),
                Packet::ReadDir(request) if dots > 0 => {
                    dots -= 1;
                    Packet::Name(Name {
                        id: request.id,
                        files: if dots == 0 {
                            vec![File::dummy("."), File::dummy("..")]
                        } else {
                            vec![File::dummy(".")]
                        },
                    })
                }
                Packet::ReadDir(request) if index < count => {
                    let end = (index + 128).min(count);
                    invalid_names = invalid_utf8;
                    let marker = if invalid_names { "~" } else { "" };
                    let files = (index..end)
                        .map(|i| File {
                            filename: format!(
                                "{marker}{i:05}{padding}{}",
                                if extra_last_byte && i + 1 == count {
                                    "a"
                                } else {
                                    ""
                                }
                            ),
                            longname: longname.clone(),
                            attrs: Node::new(0o100_600).stat(request.id).attrs,
                        })
                        .collect();
                    index = end;
                    Packet::Name(Name {
                        id: request.id,
                        files,
                    })
                }
                Packet::ReadDir(request) => Packet::error(request.id, StatusCode::Eof),
                Packet::Close(request) => Packet::Status(ok(request.id)),
                other => panic!("unexpected listing request: {other:?}"),
            };
            let mut wire = bytes::Bytes::try_from(reply).unwrap().to_vec();
            if invalid_names {
                // Skip the header, request ID and count. The marker occurs only in filenames.
                for byte in &mut wire[13..] {
                    if *byte == b'~' {
                        *byte = 0xff;
                    }
                }
            }
            if server.write_all(&wire).await.is_err() {
                break;
            }
        }
    });
    SftpProjectFs::new(Sftp::from_stream(client, None).await.unwrap())
}

#[tokio::test]
async fn whole_and_range_reads_each_open_the_file_once() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let opens = peer.read_opens.clone();
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs)), Arc::new(Utf8));

    project.read(&scope(), "original", None).await.unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    let range = project
        .read_range(&scope(), "original", 2, 4)
        .await
        .unwrap();
    assert_eq!(range.bytes, b"igin");
    assert_eq!(opens.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn project_reads_refuse_an_unknown_size_before_reading_data() {
    let mut peer = Peer::new(true, false);
    peer.original().report_size = false;
    let reads = peer.reads.clone();
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs)), Arc::new(Utf8));
    for error in [
        project
            .read_range(&scope(), "original", 0, 10)
            .await
            .unwrap_err(),
        project.read(&scope(), "original", None).await.unwrap_err(),
    ] {
        assert_eq!(
            error,
            ProjectFilesError::Fs(FsError::Io("file size is unknown".into()))
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn denied_lstat_of_entry_without_type_is_reported_as_no_access() {
    let mut peer = Peer::new(true, false);
    peer.files
        .insert("/project/denied".into(), Node::new(0o100_600));
    peer.files
        .insert("/project/missing-type".into(), Node::new(0o040_700));
    let fs = Arc::new(connect(peer).await)
        .bind_root("/project")
        .await
        .unwrap();
    let entries = fs.list("/project").await.unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "denied" && entry.kind == EntryKind::NoAccess)
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "missing-type" && entry.kind == EntryKind::Dir)
    );
}

#[tokio::test]
async fn save_through_link_keeps_the_sftp_referent_mode_and_link() {
    let mut peer = Peer::new(true, true);
    peer.original().attrs.permissions = Some(0o100_640);
    peer.files
        .insert("/project/edit-link".into(), Node::new(0o120_777));
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs.clone())), Arc::new(Utf8));

    project
        .write(&scope(), "edit-link", "edited", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        fs.lstat("/project/edit-link").await.unwrap().entry.kind,
        EntryKind::Link
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"edited");
    assert_eq!(
        fs.lstat("/project/original").await.unwrap().entry.mode,
        Some(0o640)
    );
}

fn scope() -> ProjectScope {
    ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/project").unwrap(),
    }
}

struct Files(Arc<SftpProjectFs>);

impl HostFs for Files {
    fn open<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn ProjectFs>) })
    }
}

struct Utf8;

impl FileCodec for Utf8 {
    fn decode(&self, bytes: &[u8], _: Option<FileEncoding>) -> Result<DecodedFileText, String> {
        Ok(DecodedFileText {
            text: String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())?,
            encoding: FileEncoding::Utf8,
            bom: false,
        })
    }

    fn encode(&self, text: &str, _: FileEncoding, _: bool) -> Result<Vec<u8>, String> {
        Ok(text.as_bytes().to_vec())
    }
}

async fn read_file(fs: &SftpProjectFs, path: &str) -> Vec<u8> {
    let handle = fs.open_read(path).await.unwrap();
    let bytes = handle
        .read_at(0, handle.stat().await.unwrap().known_size.unwrap())
        .await
        .unwrap();
    handle.close().await.unwrap();
    bytes
}

struct PeerExec {
    exec: Arc<dyn StageExec>,
    nonce_expected: Arc<AtomicBool>,
}

impl StageExec for PeerExec {
    fn exec<'a>(&'a self, command: &'a str) -> BoxFuture<'a, Result<ExecCapture, String>> {
        Box::pin(async move {
            let capture = self.exec.exec(command).await?;
            if command.split_whitespace().rev().nth(1) == Some("parent")
                && framed_token(
                    &capture,
                    "__TAUMINUS_PROBE_BEGIN__",
                    "__TAUMINUS_PROBE_END__",
                ) == Ok("OK_ABSENT")
            {
                self.nonce_expected.store(true, Ordering::SeqCst);
            }
            Ok(capture)
        })
    }
}

async fn connect(peer: Peer) -> SftpProjectFs {
    let nonce_expected = Arc::clone(&peer.nonce_expected);
    let mut fs = SftpProjectFs::new(connect_sftp(peer).await);
    fs.stage_privacy = Arc::new(StagePrivacy::new(Some(Arc::new(PeerExec {
        exec: Arc::new(LinuxExec),
        nonce_expected,
    }))));
    fs
}

async fn connect_sftp(peer: Peer) -> Sftp {
    let (client, server) = tokio::io::duplex(128 * 1024);
    tokio::spawn(server::run(server, peer));
    Sftp::from_stream(client, None).await.unwrap()
}

#[derive(Clone)]
struct Node {
    attrs: FileAttributes,
    data: Vec<u8>,
    report_size: bool,
    payload_started: bool,
}

impl Node {
    fn new(mode: u32) -> Self {
        Self {
            attrs: FileAttributes {
                permissions: Some(mode),
                uid: Some(1000),
                gid: Some(1001),
                mtime: Some(10),
                ..FileAttributes::default()
            },
            data: Vec::new(),
            report_size: true,
            payload_started: false,
        }
    }

    fn stat(&self, id: u32) -> Attrs {
        let mut attrs = self.attrs.clone();
        attrs.size = self.report_size.then_some(self.data.len() as u64);
        Attrs { id, attrs }
    }
}

enum OpenHandle {
    File(String, OpenFlags),
    Dir(Option<Vec<File>>),
}

#[derive(PartialEq, Eq)]
enum PeerFailure {
    Write,
    Rename,
    RenameWithReplacement,
    DestinationAppears,
    StageClose,
    StageModeWithReplacement,
    StageFstatWithReplacement,
    StageFstatWithMatchingReplacement,
    StageFstatPermanent,
    StagePreWriteFstat,
    StageBadInitialMode,
    StageProbeSwap,
    NonceWrite(usize),
    NonceTruncate,
    StageLstat,
    StageRemove,
    StageTokenWrite,
    PartialWrite,
    PartialWriteExtends,
    FirstWriteWithoutFstat,
    WriteWithoutFstat,
    RenameRollback,
    RenameRollbackRemove,
    RenameRollbackWithReplacement,
    RenameRollbackBeforeOpen,
    RenameRollbackReopenFailure,
    RenameIgnoredRollback,
}

struct PeerExtensions {
    copy_data: Option<bool>,
    posix_rename: bool,
    fsync: bool,
}

struct Peer {
    files: HashMap<String, Node>,
    windows: bool,
    requests: Arc<std::sync::Mutex<Vec<&'static str>>>,
    realpath_override: Option<(&'static str, &'static str)>,
    handles: HashMap<String, OpenHandle>,
    extensions: PeerExtensions,
    syncs: Arc<AtomicUsize>,
    failure: Option<PeerFailure>,
    mode_changes: Arc<std::sync::Mutex<Vec<u32>>>,
    pause_mode_change: Option<(Arc<Notify>, Arc<Notify>)>,
    pause_rename: Option<(Arc<Notify>, Arc<Notify>)>,
    missing_stage_checked: Option<Arc<Notify>>,
    rename_calls: Arc<AtomicUsize>,
    removed: Arc<Notify>,
    remove_calls: Arc<AtomicUsize>,
    deny_remove: bool,
    extended_size: Arc<AtomicUsize>,
    tighten_on_write: Option<&'static str>,
    tighten_during_close: Option<(Arc<Notify>, Arc<Notify>)>,
    /// Holds the close reply of the staged file, changing nothing.
    hold_close: Option<(Arc<Notify>, Arc<Notify>)>,
    lstat_status: Option<StatusCode>,
    readdir_statuses: VecDeque<StatusCode>,
    failed_closes: Option<Arc<AtomicUsize>>,
    reads: Arc<AtomicUsize>,
    read_opens: Arc<AtomicUsize>,
    creates: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    nonce_expected: Arc<AtomicBool>,
    nonce_writes: Arc<AtomicUsize>,
}

impl Peer {
    fn new(posix_rename: bool, fsync: bool) -> Self {
        Self {
            files: HashMap::from([
                ("/project".into(), Node::new(0o040_755)),
                ("/outside".into(), Node::new(0o100_644)),
                ("/project/outside-link".into(), Node::new(0o120_777)),
            ]),
            windows: false,
            requests: Arc::default(),
            realpath_override: None,
            handles: HashMap::new(),
            extensions: PeerExtensions {
                copy_data: None,
                posix_rename,
                fsync,
            },
            syncs: Arc::default(),
            failure: None,
            mode_changes: Arc::default(),
            pause_mode_change: None,
            pause_rename: None,
            missing_stage_checked: None,
            rename_calls: Arc::default(),
            removed: Arc::default(),
            remove_calls: Arc::default(),
            deny_remove: false,
            extended_size: Arc::default(),
            tighten_on_write: None,
            tighten_during_close: None,
            hold_close: None,
            lstat_status: None,
            readdir_statuses: VecDeque::new(),
            failed_closes: None,
            reads: Arc::default(),
            read_opens: Arc::default(),
            creates: Arc::default(),
            writes: Arc::default(),
            nonce_expected: Arc::default(),
            nonce_writes: Arc::default(),
        }
    }

    fn windows() -> Self {
        let mut peer = Self::new(true, false);
        peer.windows = true;
        peer.files = HashMap::from([
            ("/C:/".into(), Node::new(0o040_000)),
            ("/C:/Users/ops".into(), Node::new(0o040_000)),
            ("/C:/work".into(), Node::new(0o040_000)),
            ("/C:/work/reports".into(), Node::new(0o040_000)),
            (
                "/C:/work/reports/outward-junction".into(),
                Node::new(0o040_000),
            ),
            ("/C:/outside".into(), Node::new(0o040_000)),
            ("/C:/outside/secret.txt".into(), Node::new(0o100_666)),
        ]);
        for node in peer.files.values_mut() {
            node.attrs.uid = None;
            node.attrs.gid = None;
        }
        peer.files.get_mut("/C:/outside/secret.txt").unwrap().data = b"outside data".to_vec();
        peer
    }

    fn record(&self, request: &'static str) {
        if self.windows {
            self.requests.lock().unwrap().push(request);
        }
    }

    fn original(&mut self) -> &mut Node {
        let node = self
            .files
            .entry("/project/original".into())
            .or_insert_with(|| Node::new(0o100_644));
        node.data = b"original bytes".to_vec();
        node
    }

    fn file_handle(&self, handle: &str, required: OpenFlags) -> Result<&str, StatusReply> {
        match self.handles.get(handle) {
            Some(OpenHandle::File(path, flags)) if flags.contains(required) => Ok(path),
            _ => Err(StatusCode::Failure.into()),
        }
    }

    fn existing(&self, path: &str) -> Result<&Node, StatusReply> {
        self.files
            .get(path)
            .ok_or_else(|| StatusCode::NoSuchFile.into())
    }

    fn referent(path: &str) -> &str {
        match path {
            "/project/outside-link" => "/outside",
            "/project/edit-link" => "/project/original",
            "/C:/work/reports/outward-junction/secret.txt" => "/C:/outside/secret.txt",
            _ => path,
        }
    }

    fn move_node(&mut self, from: &str, to: String) -> Result<(), StatusReply> {
        let node = self.files.remove(from).ok_or(StatusCode::NoSuchFile)?;
        // Open handles follow the object when the fixture moves it out of the way.
        for handle in self.handles.values_mut() {
            if let OpenHandle::File(path, _) = handle
                && path == from
            {
                path.clone_from(&to);
            }
        }
        self.files.insert(to, node);
        Ok(())
    }

    fn swap_stage(&mut self, path: &str) -> Result<(), StatusReply> {
        self.move_node(path, "/project/retired-stage".into())?;
        let mut foreign = Node::new(0o100_640);
        foreign.attrs.uid = Some(2000);
        foreign.data = b"foreign".to_vec();
        self.files.insert(path.into(), foreign);
        Ok(())
    }

    fn check_rename(&mut self, from: &str) -> Result<(), StatusReply> {
        self.rename_calls.fetch_add(1, Ordering::SeqCst);
        match self.failure {
            Some(PeerFailure::RenameWithReplacement) => {
                self.swap_stage(from)?;
                Err(StatusCode::PermissionDenied.into())
            }
            Some(
                PeerFailure::Rename
                | PeerFailure::RenameRollback
                | PeerFailure::RenameRollbackRemove
                | PeerFailure::RenameRollbackWithReplacement
                | PeerFailure::RenameRollbackBeforeOpen
                | PeerFailure::RenameRollbackReopenFailure
                | PeerFailure::RenameIgnoredRollback,
            ) => Err(StatusCode::PermissionDenied.into()),
            _ => Ok(()),
        }
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

fn take_string(data: &mut &[u8]) -> String {
    let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
    let text = std::str::from_utf8(&data[4..4 + len]).unwrap().to_owned();
    *data = &data[4 + len..];
    text
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "The in-memory peer uses the async handler signatures and returns statuses with ?"
)]
impl Handler for Peer {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        if self.extensions.copy_data.is_some() {
            version.extensions.insert("copy-data".into(), "1".into());
        }
        if self.extensions.posix_rename {
            version.extensions.insert(POSIX_RENAME.into(), "1".into());
        }
        if self.extensions.fsync {
            version
                .extensions
                .insert(russh_sftp::extensions::FSYNC.into(), "1".into());
        }
        Ok(version)
    }

    async fn open(
        &mut self,
        id: u32,
        path: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        self.record(if flags.contains(OpenFlags::WRITE) {
            "open_write"
        } else {
            "open"
        });
        if !flags.contains(OpenFlags::CREATE)
            && path == "/project/staged"
            && self.failure == Some(PeerFailure::RenameRollbackReopenFailure)
            && self.rename_calls.load(Ordering::SeqCst) > 0
        {
            return Err(StatusCode::Failure.into());
        }
        if !flags.contains(OpenFlags::CREATE)
            && path == "/project/staged"
            && self.failure == Some(PeerFailure::RenameRollbackBeforeOpen)
        {
            self.failure = None;
            self.swap_stage(&path)?;
        }
        if flags.contains(OpenFlags::READ) {
            self.read_opens.fetch_add(1, Ordering::SeqCst);
        }
        if flags.contains(OpenFlags::CREATE) {
            self.creates.fetch_add(1, Ordering::SeqCst);
            if self.files.contains_key(&path) {
                return Err(StatusCode::Failure.into());
            }
            let mode = if self.failure == Some(PeerFailure::StageBadInitialMode) {
                0o644
            } else {
                attrs.permissions.unwrap_or(0o644)
            };
            let mut node = Node::new(0o100_000 | mode);
            if self.windows {
                let stage = path.contains(".tauminus-save-") || path.ends_with("/staged");
                if stage {
                    self.mode_changes.lock().unwrap().extend(attrs.permissions);
                } else {
                    assert_eq!(attrs.permissions, None);
                }
                node.attrs.uid = None;
                node.attrs.gid = None;
                node.attrs.permissions = Some(0o100_666);
            }
            self.files.insert(path.clone(), node);
        }
        let node = self.existing(Self::referent(&path))?;
        if !self.windows
            && !flags.contains(OpenFlags::CREATE)
            && let Some(mode) = node.attrs.permissions
            && ((flags.contains(OpenFlags::READ) && mode & 0o400 == 0)
                || (flags.contains(OpenFlags::WRITE) && mode & 0o200 == 0))
        {
            return Err(StatusCode::PermissionDenied.into());
        }
        assert!(!flags.contains(OpenFlags::TRUNCATE));
        let handle = id.to_string();
        self.handles
            .insert(handle.clone(), OpenHandle::File(path, flags));
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.record("close");
        let closed = self.handles.remove(&handle).ok_or(StatusCode::Failure)?;
        if matches!(&closed, OpenHandle::File(_, flags) if flags.contains(OpenFlags::WRITE))
            && let Some((closing, release)) = self.tighten_during_close.take()
        {
            self.files
                .get_mut("/project/original")
                .unwrap()
                .attrs
                .permissions = Some(0o100_600);
            closing.notify_one();
            release.notified().await;
        }
        if matches!(&closed, OpenHandle::File(_, flags) if flags.contains(OpenFlags::WRITE))
            && let Some((closing, release)) = self.hold_close.take()
        {
            closing.notify_one();
            release.notified().await;
        }
        if matches!(&closed, OpenHandle::File(_, flags) if flags.contains(OpenFlags::WRITE | OpenFlags::CREATE))
            && self.failure == Some(PeerFailure::StageClose)
        {
            return Err(StatusCode::Failure.into());
        }
        if let OpenHandle::File(path, flags) = closed
            && flags.contains(OpenFlags::WRITE)
            && self.failure == Some(PeerFailure::StageFstatWithReplacement)
        {
            let original = self.existing(&path)?;
            let mut foreign = Node::new(0o100_600);
            foreign.data = b"other".to_vec();
            foreign.attrs.mtime = original.attrs.mtime;
            self.files.insert(path, foreign);
        }
        if let Some(failed_closes) = &self.failed_closes {
            failed_closes.fetch_add(1, Ordering::Relaxed);
            return Err(StatusCode::Failure.into());
        }
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        self.record("read");
        self.reads.fetch_add(1, Ordering::SeqCst);
        let node = self.existing(Self::referent(self.file_handle(&handle, OpenFlags::READ)?))?;
        let start = usize::try_from(offset).unwrap().min(node.data.len());
        if start == node.data.len() {
            return Err(StatusCode::Eof.into());
        }
        // Short successful replies exercise reading to the requested length or EOF.
        let end = (start + (len as usize).min(3)).min(node.data.len());
        Ok(Data {
            id,
            data: node.data[start..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        mut data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        self.record("write");
        let path = self.file_handle(&handle, OpenFlags::WRITE)?.to_owned();
        if self.nonce_expected.swap(false, Ordering::SeqCst) {
            assert_eq!((offset, data.len()), (0, CLEANUP_TOKEN_LEN));
            self.nonce_writes.fetch_add(1, Ordering::SeqCst);
            let node = self.files.get_mut(&path).unwrap();
            if let Some(PeerFailure::NonceWrite(accepted)) = self.failure {
                data.truncate(accepted);
                node.data = data;
                return Err(StatusCode::PermissionDenied.into());
            }
            node.data = data;
            if self.failure == Some(PeerFailure::StageProbeSwap) {
                let mut foreign = node.clone();
                foreign.data.fill(0x78);
                self.move_node(&path, "/project/retired-stage".into())?;
                self.files.insert(path, foreign);
            }
            return Ok(ok(id));
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.files.get_mut(&path).unwrap().payload_started = true;
        if matches!(
            self.failure,
            Some(PeerFailure::Write | PeerFailure::WriteWithoutFstat)
        ) || (self.failure == Some(PeerFailure::PartialWrite) && offset > 0)
            || self.failure == Some(PeerFailure::StageTokenWrite) && data.len() == 32
            || self.failure == Some(PeerFailure::FirstWriteWithoutFstat) && data.len() != 32
        {
            return Err(StatusCode::Failure.into());
        }
        let partial_extension =
            self.failure == Some(PeerFailure::PartialWriteExtends) && offset > 0;
        if partial_extension {
            data.truncate(data.len() / 2);
        }
        let node = self.files.get_mut(&path).unwrap();
        let start = usize::try_from(offset).unwrap();
        let end = start + data.len();
        if end > node.data.len() {
            node.data.resize(end, 0);
        }
        node.data[start..end].copy_from_slice(&data);
        node.attrs.mtime = Some(11);
        if partial_extension {
            self.extended_size.store(node.data.len(), Ordering::Relaxed);
            return Err(StatusCode::Failure.into());
        }
        if let Some(target) = self.tighten_on_write.take() {
            assert_eq!(node.attrs.permissions.map(|mode| mode & 0o777), Some(0o600));
            self.files.get_mut(target).unwrap().attrs.permissions = Some(0o100_600);
        }
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        self.record("realpath");
        let path = match (self.windows, path.as_str()) {
            (_, path) if self.realpath_override.is_some_and(|(from, _)| from == path) => {
                self.realpath_override.unwrap().1
            }
            (true, ".") => "/C:/Users/ops",
            (false, ".") => "/home/ops",
            (true, path) => path,
            (false, path) => Self::referent(path),
        };
        self.existing(Self::referent(path))?;
        Ok(Name {
            id,
            files: vec![File::dummy(path)],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.record("stat");
        Ok(self.existing(Self::referent(&path))?.stat(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.record("lstat");
        if path == "/project/staged"
            && !self.files.contains_key(&path)
            && let Some(checked) = &self.missing_stage_checked
        {
            checked.notify_one();
        }
        if self.failure == Some(PeerFailure::StageLstat) && path == "/project/staged" {
            return Err(StatusCode::PermissionDenied.into());
        }
        if let Some(status) = self.lstat_status {
            return Err(status.into());
        }
        if path == "/project/denied" {
            return Err(StatusCode::PermissionDenied.into());
        }
        let path = if self.windows {
            Self::referent(&path)
        } else {
            &path
        };
        Ok(self.existing(path)?.stat(id))
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        self.record("fstat");
        let path = self.file_handle(&handle, OpenFlags::empty())?.to_owned();
        let payload_started = self.existing(Self::referent(&path))?.payload_started;
        if self.failure == Some(PeerFailure::StagePreWriteFstat)
            && (path == "/project/staged" || path.contains(".tauminus-save-"))
        {
            return Err(StatusCode::PermissionDenied.into());
        }
        if matches!(
            self.failure,
            Some(
                PeerFailure::PartialWrite
                    | PeerFailure::PartialWriteExtends
                    | PeerFailure::FirstWriteWithoutFstat
            )
        ) && path == "/project/staged"
            && payload_started
        {
            return Err(StatusCode::PermissionDenied.into());
        }
        if let Ok(writable) = self.file_handle(&handle, OpenFlags::WRITE) {
            if self.failure == Some(PeerFailure::StageFstatWithMatchingReplacement)
                && writable == "/project/staged"
                && !self.existing(&path)?.data.is_empty()
            {
                let mut foreign = Node::new(0o100_600);
                foreign.attrs.mtime = Some(12);
                foreign.data.clone_from(&self.existing(&path)?.data);
                let retired = "/project/retired-stage".to_owned();
                self.move_node(&path, retired.clone())?;
                self.files.insert(path.clone(), foreign);
                self.handles
                    .insert(handle, OpenHandle::File(retired, OpenFlags::WRITE));
                return Err(StatusCode::PermissionDenied.into());
            }
            let reject = match self.failure {
                Some(PeerFailure::StageFstatPermanent) => {
                    payload_started
                        && (writable == "/project/staged" || writable.contains(".tauminus-save-"))
                }
                Some(PeerFailure::WriteWithoutFstat) => payload_started,
                Some(
                    PeerFailure::StageFstatWithReplacement
                    | PeerFailure::StageFstatWithMatchingReplacement
                    | PeerFailure::StageLstat
                    | PeerFailure::StageRemove
                    | PeerFailure::StageTokenWrite,
                ) => !self.existing(&path)?.data.is_empty(),
                _ => false,
            };
            if reject {
                return Err(StatusCode::PermissionDenied.into());
            }
        }
        let mut reply = self.existing(Self::referent(&path))?.stat(id);
        if self.windows {
            reply.attrs.permissions = Some(0o100_600);
            reply.attrs.uid = Some(0);
            reply.attrs.gid = Some(0);
        }
        Ok(reply)
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.record("setstat");
        let node = self.files.get_mut(&path).ok_or(StatusCode::NoSuchFile)?;
        self.mode_changes.lock().unwrap().extend(attrs.permissions);
        node.attrs.permissions = attrs.permissions.map(|mode| 0o100_000 | mode);
        Ok(ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.record("fsetstat");
        if let Some(size) = attrs.size {
            let path = self.file_handle(&handle, OpenFlags::WRITE)?.to_owned();
            self.files
                .get_mut(&path)
                .unwrap()
                .data
                .resize(usize::try_from(size).unwrap(), 0);
            if self.failure == Some(PeerFailure::NonceTruncate) {
                return Err(StatusCode::Failure.into());
            }
        }
        let Some(mode) = attrs.permissions else {
            return Ok(ok(id));
        };
        if self.failure == Some(PeerFailure::StageModeWithReplacement) {
            let path = self.file_handle(&handle, OpenFlags::empty())?.to_owned();
            self.failure = None;
            self.swap_stage(&path)?;
        }
        if mode == 0o600 {
            match self.failure {
                Some(PeerFailure::RenameRollback) => {
                    return Err(StatusCode::PermissionDenied.into());
                }
                Some(PeerFailure::RenameIgnoredRollback) => return Ok(ok(id)),
                _ => {}
            }
        }
        let path = self.file_handle(&handle, OpenFlags::empty())?.to_owned();
        self.mode_changes.lock().unwrap().push(mode);
        assert_eq!(mode & !0o777, 0);
        self.files.get_mut(&path).unwrap().attrs.permissions = Some(0o100_000 | mode);
        if mode == 0o600 && self.failure == Some(PeerFailure::RenameRollbackRemove) {
            return Err(StatusCode::PermissionDenied.into());
        }
        if mode == 0o600 && self.failure == Some(PeerFailure::RenameRollbackWithReplacement) {
            self.swap_stage(&path)?;
        }
        if let Some((applied, release_ack)) = self.pause_mode_change.take() {
            applied.notify_one();
            release_ack.notified().await;
        }
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        self.record("opendir");
        if path == "/restricted" {
            return Err(StatusCode::PermissionDenied.into());
        }
        if !self.existing(&path)?.attrs.is_dir() {
            return Err(StatusCode::Failure.into());
        }
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let listing = self
            .files
            .iter()
            .filter_map(|(path, node)| {
                let name = path.strip_prefix(&prefix)?;
                if name.contains('/') {
                    return None;
                }
                Some(File {
                    filename: name.into(),
                    longname: format!("-rw-r--r-- 1 editor staff 0 Oct 01 08:15 {name}"),
                    attrs: if matches!(name, "denied" | "missing-type") {
                        FileAttributes::default()
                    } else {
                        node.stat(id).attrs
                    },
                })
            })
            .collect();
        let handle = id.to_string();
        self.handles
            .insert(handle.clone(), OpenHandle::Dir(Some(listing)));
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        self.record("readdir");
        if let Some(status) = self.readdir_statuses.pop_front() {
            return Err(status.into());
        }
        match self.handles.get_mut(&handle) {
            Some(OpenHandle::Dir(listing)) => listing
                .take()
                .filter(|files| !files.is_empty())
                .map(|files| Name { id, files })
                .ok_or_else(|| StatusCode::Eof.into()),
            _ => Err(StatusCode::Failure.into()),
        }
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.record("mkdir");
        if self.files.contains_key(&path) {
            return Err(StatusCode::Failure.into());
        }
        self.files.insert(path, Node::new(0o040_755));
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        self.record("remove");
        self.remove_calls.fetch_add(1, Ordering::Relaxed);
        if self.deny_remove
            || matches!(
                self.failure,
                Some(PeerFailure::StageRemove | PeerFailure::RenameRollbackRemove)
            )
        {
            return Err(StatusCode::PermissionDenied.into());
        }
        // A staged file must be closed before it is removed, including on failure.
        assert!(
            !self
                .handles
                .values()
                .any(|h| matches!(h, OpenHandle::File(name, _) if *name == path))
        );
        self.files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        self.removed.notify_one();
        Ok(ok(id))
    }

    async fn rename(&mut self, id: u32, from: String, to: String) -> Result<Status, Self::Error> {
        self.record("rename");
        self.check_rename(&from)?;
        if self.failure == Some(PeerFailure::DestinationAppears) {
            let mut destination = Node::new(0o100_640);
            destination.data = b"existing destination".to_vec();
            self.files.insert(to.clone(), destination);
        }
        if self.files.contains_key(&to) {
            return Err(StatusCode::Failure.into());
        }
        self.move_node(&from, to)?;
        Ok(ok(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        self.record("extended");
        let mut data = data.as_slice();
        match request.as_str() {
            "copy-data" if self.extensions.copy_data == Some(true) => {
                let from = take_string(&mut data);
                assert_eq!(&data[..16], &[0; 16]);
                data = &data[16..];
                let to = take_string(&mut data);
                assert_eq!(data, &[0; 8]);
                data = &[];
                let bytes = self
                    .existing(self.file_handle(&from, OpenFlags::READ)?)?
                    .data
                    .clone();
                let path = self.file_handle(&to, OpenFlags::WRITE)?.to_owned();
                let destination = self.files.get_mut(&path).unwrap();
                destination.payload_started = true;
                destination.data = bytes;
            }
            POSIX_RENAME if self.extensions.posix_rename => {
                let from = take_string(&mut data);
                let to = take_string(&mut data);
                self.check_rename(&from)?;
                self.move_node(&from, to)?;
                if let Some((applied, release)) = self.pause_rename.take() {
                    applied.notify_one();
                    release.notified().await;
                }
            }
            russh_sftp::extensions::FSYNC if self.extensions.fsync => {
                let handle = take_string(&mut data);
                self.file_handle(&handle, OpenFlags::WRITE)?;
                self.syncs.fetch_add(1, Ordering::Relaxed);
            }
            _ => return Err(StatusCode::OpUnsupported.into()),
        }
        assert_eq!(data, b"");
        Ok(Packet::Status(ok(id)))
    }
}

#[tokio::test]
async fn copy_data_prefers_server_and_falls_back_if_rejected_or_missing() {
    for report_size in [true, false] {
        for support in [Some(true), Some(false), None] {
            let mut peer = Peer::new(true, false);
            peer.original().report_size = report_size;
            peer.extensions.copy_data = support;
            let reads = Arc::clone(&peer.reads);
            let fs = connect(peer).await;
            let stage = fs
                .copy_to_staged("/project/original", "/project/staged", None)
                .await
                .unwrap();
            assert_eq!(reads.load(Ordering::SeqCst) == 0, support == Some(true));
            stage.publish_no_replace("/project/copied").await.unwrap();
            assert_eq!(read_file(&fs, "/project/copied").await, b"original bytes");
        }
    }
}

#[tokio::test]
async fn copy_data_without_source_size_cleans_up_after_destination_stat_failure() {
    let mut peer = Peer::new(true, false);
    peer.original().report_size = false;
    peer.extensions.copy_data = Some(true);
    peer.failure = Some(PeerFailure::StageFstatPermanent);
    let fs = connect(peer).await;
    assert!(
        fs.copy_to_staged("/project/original", "/project/staged", None)
            .await
            .is_err()
    );
    assert!(matches!(
        fs.lstat("/project/staged").await,
        Err(FsError::NotFound(_))
    ));
    let original = fs.open_read("/project/original").await.unwrap();
    assert_eq!(original.read_at(0, 64).await.unwrap(), b"original bytes");
    original.close().await.unwrap();
}

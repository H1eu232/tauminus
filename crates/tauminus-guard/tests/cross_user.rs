// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Peers of another user, made real with `sudo`. Ignored by default since
//! they need passwordless `sudo`; CI runs them on Linux with `--ignored`.

#![cfg(target_os = "linux")]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run sudo and the helper as a child process and wait on it"
)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

const HELPER: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const STEM: &str = "0011223344556677-8899aabbccddeeff";
const AGENT: &str = "00000000000000000000000000000001";

/// Listens on `argv[1]` as root, chowns it to `argv[2]` with mode 0600,
/// prints `ready`, then prints how many bytes the first peer sent within
/// 3 s, or `none` when no peer came.
const LISTENER: &str = r"
import os, socket, sys
path, owner = sys.argv[1], int(sys.argv[2])
s = socket.socket(socket.AF_UNIX)
s.bind(path)
os.chown(path, owner, owner)
os.chmod(path, 0o600)
s.listen(4)
print('ready', flush=True)
s.settimeout(3)
try:
    c, _ = s.accept()
except socket.timeout:
    print('none', flush=True)
    sys.exit(0)
c.settimeout(1)
got = b''
try:
    while True:
        chunk = c.recv(65536)
        if not chunk:
            break
        got += chunk
except socket.timeout:
    pass
print(len(got), flush=True)
";

/// Connects to `argv[1]` as root, sends `argv[2]` as one frame and prints
/// how many bytes came back before the broker closed.
const CLIENT: &str = r"
import socket, struct, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
body = sys.argv[2].encode()
got = b''
try:
    s.sendall(struct.pack('>I', len(body)) + body)
    s.settimeout(5)
    while True:
        chunk = s.recv(65536)
        if not chunk:
            break
        got += chunk
except socket.timeout:
    print('timeout', flush=True)
    sys.exit(0)
except (BrokenPipeError, ConnectionResetError):
    pass
print(len(got), flush=True)
";

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let mut bytes = [0_u8; 8];
        fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut bytes)
            .unwrap();
        let name = u64::from_be_bytes(bytes);
        let path = PathBuf::from(format!("/tmp/tgx-{name:016x}"));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path.join("guard"))
            .unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join(format!("guard/{STEM}.sock"))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = Command::new("sudo")
            .args(["-n", "rm", "-f"])
            .arg(self.socket())
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn uid() -> u32 {
    let text = fs::read_to_string("/proc/self/status").unwrap();
    let line = text.lines().find(|l| l.starts_with("Uid:")).unwrap();
    line.split_whitespace().nth(2).unwrap().parse().unwrap()
}

fn root_listener(socket: &Path, owner: u32) -> (Child, BufReader<ChildStdout>) {
    let mut child = Command::new("sudo")
        .args(["-n", "python3", "-I", "-c", LISTENER])
        .arg(socket)
        .arg(owner.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sudo python3");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
    (child, stdout)
}

fn run_check(dir: &Dir) -> (Option<i32>, String) {
    let mut child = Command::new(HELPER)
        .args(["check", "--socket"])
        .arg(dir.socket())
        .arg("--spool")
        .arg(dir.0.join(format!("spool/{STEM}.jsonl")))
        .env_clear()
        .env("TAUMINUS_AGENT", AGENT)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = json!({"cwd": "/", "tool_input": {"command": "ls"}}).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn last_line(mut stdout: BufReader<ChildStdout>) -> String {
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    line.trim().to_owned()
}

#[test]
#[ignore = "needs passwordless sudo"]
fn a_socket_owned_by_another_user_is_refused_without_connecting() {
    let dir = Dir::new();
    let nobody = 65534;
    let (mut child, stdout) = root_listener(&dir.socket(), nobody);
    let (code, stderr) = run_check(&dir);
    assert_eq!(code, Some(2));
    assert!(stderr.starts_with("wrong-socket-owner: "), "{stderr}");
    assert_eq!(last_line(stdout), "none");
    child.wait().unwrap();
}

#[test]
#[ignore = "needs passwordless sudo"]
fn a_listener_of_another_user_gets_nothing_written() {
    let dir = Dir::new();
    // The path is this user's; the process behind it is root's.
    let (mut child, stdout) = root_listener(&dir.socket(), uid());
    let (code, stderr) = run_check(&dir);
    assert_eq!(code, Some(2));
    assert!(stderr.starts_with("wrong-broker: "), "{stderr}");
    assert_eq!(last_line(stdout), "0");
    child.wait().unwrap();
}

#[test]
#[ignore = "needs passwordless sudo"]
fn the_broker_closes_a_peer_of_another_user_unread() {
    let dir = Dir::new();
    let socket = dir.socket();
    let mut broker = Command::new(HELPER)
        .args(["broker", "--socket"])
        .arg(&socket)
        .env_clear()
        .env("HOME", &dir.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = broker.stdin.take().unwrap();
    let mut stdout = broker.stdout.take().unwrap();
    let send = |stdin: &mut std::process::ChildStdin, value: Value| {
        let body = serde_json::to_vec(&value).unwrap();
        stdin
            .write_all(&u32::try_from(body.len()).unwrap().to_be_bytes())
            .unwrap();
        stdin.write_all(&body).unwrap();
    };
    send(&mut stdin, json!({"type": "hello", "protocol": 1}));
    // hello, then bound.
    for _ in 0..2 {
        let mut prefix = [0_u8; 4];
        stdout.read_exact(&mut prefix).unwrap();
        let mut body = vec![0_u8; u32::from_be_bytes(prefix) as usize];
        stdout.read_exact(&mut body).unwrap();
    }
    send(
        &mut stdin,
        json!({"type": "policy", "revision": 1, "active": true, "allow": [], "deny": []}),
    );
    send(
        &mut stdin,
        json!({"type": "register", "agent": AGENT, "session": null, "name": "a"}),
    );
    std::thread::sleep(Duration::from_millis(200));
    let request = json!({
        "type": "check", "protocol": 1, "agent": AGENT, "session": null,
        "cwd": "/", "command": "ls"
    })
    .to_string();
    let output = Command::new("sudo")
        .args(["-n", "python3", "-I", "-c", CLIENT])
        .arg(&socket)
        .arg(&request)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "0",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The same request from this user gets its verdict.
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let body = request.into_bytes();
    stream
        .write_all(&u32::try_from(body.len()).unwrap().to_be_bytes())
        .unwrap();
    stream.write_all(&body).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert!(String::from_utf8_lossy(&reply).contains("\"allow\""));
    drop(stdin);
    broker.wait().unwrap();
}

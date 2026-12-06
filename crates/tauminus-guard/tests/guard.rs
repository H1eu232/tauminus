// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The helper binary end to end: a broker driven over its stdin and stdout
//! as the desktop drives it, and checks run as a hook runs them.

#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the helper as a child process and wait on it"
)]
#![allow(
    clippy::assert_is_empty,
    reason = "assert_eq! on bytes needs a typed empty slice; is_empty reads better"
)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HELPER: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const STEM: &str = "0011223344556677-8899aabbccddeeff";
const FLAGGED: &str = "rm -rf /srv/app";
const CLEAN: &str = "git status";

fn key(n: usize) -> String {
    format!("{n:032x}")
}

/// A private folder under /tmp, short enough for a socket path.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let mut bytes = [0_u8; 8];
        fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut bytes)
            .unwrap();
        let name = u64::from_be_bytes(bytes);
        let path = PathBuf::from(format!("/tmp/tgi-{name:016x}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn frame(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap();
    let mut bytes = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
    bytes.extend(body);
    bytes
}

fn read_frame(reader: &mut impl Read) -> Option<Value> {
    let mut prefix = [0_u8; 4];
    reader.read_exact(&mut prefix).ok()?;
    let mut body = vec![0_u8; u32::from_be_bytes(prefix) as usize];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// A broker process and the desktop's end of its channel.
struct Broker {
    dir: Dir,
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    frames: Receiver<Value>,
    socket: PathBuf,
    spool: PathBuf,
    home: PathBuf,
    beating: Arc<Mutex<bool>>,
    /// While set, the desktop's end stops reading the broker's stdout after
    /// the frame it is reading.
    paused: Arc<AtomicBool>,
}

impl Broker {
    /// Starts a broker, says hello, waits for `bound`, sends policy
    /// revision 1 and registers agents 1 to `agents`.
    fn start(agents: usize) -> Self {
        let dir = Dir::new();
        let home = dir.0.join("home");
        fs::create_dir(&home).unwrap();
        let socket = dir.0.join(format!("run/tauminus/guard/{STEM}.sock"));
        let mut child = Command::new(HELPER)
            .args(["broker", "--socket"])
            .arg(&socket)
            .env_clear()
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (send, frames) = mpsc::channel();
        let paused = Arc::new(AtomicBool::new(false));
        let reader_paused = Arc::clone(&paused);
        thread::spawn(move || {
            loop {
                while reader_paused.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                }
                let Some(value) = read_frame(&mut stdout) else {
                    return;
                };
                if send.send(value).is_err() {
                    return;
                }
            }
        });
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let spool = home.join(format!(".local/state/tauminus/guard-spool/{STEM}.jsonl"));
        let broker = Self {
            dir,
            child,
            stdin,
            frames,
            socket,
            spool,
            home,
            beating: Arc::new(Mutex::new(false)),
            paused,
        };
        broker.send(&json!({"type": "hello", "protocol": 1}));
        // A debug broker hashes its own 45 MB binary before it says hello,
        // which takes seconds on a loaded machine; a release one takes ms.
        let hello = broker.expect_within("hello", Duration::from_secs(60));
        assert_eq!(hello["protocol"], 1);
        assert_eq!(hello["spool"], broker.spool.to_str().unwrap());
        assert_eq!(hello["helper"]["sha256"].as_str().unwrap().len(), 64);
        broker.expect("bound");
        broker.send(&json!({
            "type": "policy", "revision": 1, "active": true, "allow": [], "deny": []
        }));
        broker.expect("applied");
        for n in 1..=agents {
            broker.send(&json!({
                "type": "register", "agent": key(n), "session": null, "name": "agent"
            }));
            broker.expect("registered");
        }
        broker
    }

    fn send(&self, value: &Value) {
        if let Some(stdin) = self.stdin.lock().unwrap().as_mut() {
            let _ = stdin.write_all(&frame(value));
            let _ = stdin.flush();
        }
    }

    /// Sends a heartbeat every second until `stop_beating`.
    fn beat(&self) {
        *self.beating.lock().unwrap() = true;
        let stdin = Arc::clone(&self.stdin);
        let beating = Arc::clone(&self.beating);
        thread::spawn(move || {
            let mut seq = 0;
            while *beating.lock().unwrap() {
                seq += 1;
                let beat = json!({"type": "heartbeat", "seq": seq, "revision": 1});
                if let Some(stdin) = stdin.lock().unwrap().as_mut() {
                    let _ = stdin.write_all(&frame(&beat));
                }
                thread::sleep(Duration::from_millis(500));
            }
        });
    }

    fn stop_beating(&self) {
        *self.beating.lock().unwrap() = false;
    }

    /// The next frame of `kind`, skipping heartbeats.
    fn expect(&self, kind: &str) -> Value {
        self.expect_within(kind, Duration::from_secs(10))
    }

    fn expect_within(&self, kind: &str, within: Duration) -> Value {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let value = self
                .frames
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {kind} frame"));
            if value["type"] == "heartbeat" && kind != "heartbeat" {
                continue;
            }
            assert_eq!(value["type"], kind, "{value}");
            return value;
        }
    }

    /// Frames until none arrives for `quiet`.
    fn drain(&self, quiet: Duration) -> Vec<Value> {
        let mut values = Vec::new();
        while let Ok(value) = self.frames.recv_timeout(quiet) {
            if value["type"] != "heartbeat" {
                values.push(value);
            }
        }
        values
    }

    fn check(&self, agent: usize, command: &str) -> Child {
        check(&self.socket, &self.spool, agent, command)
    }

    /// Closes stdin and waits for the process.
    fn finish(mut self) -> (Output, Dir) {
        self.stop_beating();
        self.stdin.lock().unwrap().take();
        let stderr = {
            let mut text = Vec::new();
            self.child
                .stderr
                .take()
                .unwrap()
                .read_to_end(&mut text)
                .unwrap();
            text
        };
        let status = self.child.wait().unwrap();
        (
            Output {
                status,
                stdout: Vec::new(),
                stderr,
            },
            self.dir,
        )
    }
}

fn hook_input(command: &str) -> Vec<u8> {
    json!({"cwd": "/srv", "tool_name": "Bash", "tool_input": {"command": command}})
        .to_string()
        .into_bytes()
}

fn check(socket: &Path, spool: &Path, agent: usize, command: &str) -> Child {
    let mut child = Command::new(HELPER)
        .args(["check", "--socket"])
        .arg(socket)
        .arg("--spool")
        .arg(spool)
        .env_clear()
        .env("TAUMINUS_AGENT", key(agent))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&hook_input(command)).unwrap();
    drop(stdin);
    child
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn version_prints_the_protocol() {
    let output = Command::new(HELPER).arg("version").output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("tauminus-guard ") && text.trim_end().ends_with("protocol 1"));
    // Exactly what the app compares with before it runs a helper on a host.
    assert_eq!(
        text,
        format!(
            "tauminus-guard {} protocol {}\n",
            tauminus_domain::agent_journal::HELPER_VERSION,
            tauminus_domain::agent_journal::HELPER_PROTOCOL
        )
    );
}

#[test]
fn unknown_arguments_exit_with_usage() {
    let output = Command::new(HELPER).arg("brokr").output().unwrap();
    assert_eq!(output.status.code(), Some(64));
}

#[test]
fn check_with_no_socket_says_policy_unavailable_within_two_seconds() {
    let dir = Dir::new();
    let folder = dir.0.join("guard");
    let spool = dir.0.join(format!("spool/{STEM}.jsonl"));
    // From spawn to process exit. A lock-free denial takes milliseconds; the
    // bound is the 2 s of the acceptance line less 500 ms of tolerance for a
    // loaded host.
    let run = |limit: Duration| {
        let start = Instant::now();
        let output = check(&folder.join(format!("{STEM}.sock")), &spool, 1, CLEAN)
            .wait_with_output()
            .unwrap();
        assert!(start.elapsed() < limit, "{:?}", start.elapsed());
        assert_eq!(output.status.code(), Some(2));
        assert!(
            stderr(&output).contains("policy unavailable"),
            "{}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty());
    };
    // No folder yet, then a folder with no socket in it.
    let quick = Duration::from_millis(1500);
    run(quick);
    fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
    run(quick);
    assert_eq!(fs::read_to_string(&spool).unwrap().lines().count(), 2);
    // The spool is busy: the write gives up its lock wait after 1 s, and the
    // process has still exited well before the 2 s.
    let _lock = hold_spool_lock(&spool);
    run(Duration::from_millis(1700));
    assert_eq!(fs::read_to_string(&spool).unwrap().lines().count(), 2);
}

/// A listener that never accepts, with its backlog full, so the next
/// `connect` blocks. Returns what keeps it full.
#[cfg(target_os = "linux")]
fn full_backlog(path: &Path) -> (std::os::fd::OwnedFd, Vec<std::os::fd::OwnedFd>) {
    use nix::errno::Errno;
    use nix::sys::socket::{
        AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, connect, listen, socket,
    };
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    let addr = UnixAddr::new(path).unwrap();
    // A backlog of 1, not the default, which holds thousands.
    let listener = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .unwrap();
    bind(listener.as_raw_fd(), &addr).unwrap();
    listen(&listener, Backlog::new(1).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut clients = Vec::new();
    for _ in 0..64 {
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_NONBLOCK,
            None,
        )
        .unwrap();
        match connect(fd.as_raw_fd(), &addr) {
            Ok(()) => clients.push(fd),
            Err(Errno::EAGAIN) => return (listener, clients),
            Err(error) => panic!("connect: {error}"),
        }
    }
    panic!("the backlog never filled");
}

/// A real process against a socket that takes no call, with the spool busy:
/// the connect window ends at 1.8 s, the spool wait adds nothing, and the
/// process has exited with the denial printed before the 2 s.
#[cfg(target_os = "linux")]
#[test]
fn a_socket_that_takes_no_call_and_a_busy_spool_exit_before_two_seconds() {
    let dir = Dir::new();
    let folder = dir.0.join("guard");
    fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
    let spool_folder = dir.0.join("spool");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&spool_folder)
        .unwrap();
    let spool = spool_folder.join(format!("{STEM}.jsonl"));
    let socket = folder.join(format!("{STEM}.sock"));
    let _backlog = full_backlog(&socket);
    let _lock = hold_spool_lock(&spool);
    let start = Instant::now();
    let output = check(&socket, &spool, 1, CLEAN).wait_with_output().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).starts_with("connect-timeout: "),
        "{}",
        stderr(&output)
    );
    assert!(output.stdout.is_empty());
    // The window is 1.8 s. The tolerance of 150 ms is the spawn, the print
    // and the exit, and it leaves 50 ms to the acceptance line.
    assert!(elapsed >= Duration::from_millis(1700), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(1950), "{elapsed:?}");
}

#[test]
fn a_closed_stderr_still_denies_with_exit_2() {
    let dir = Dir::new();
    let socket = dir.0.join(format!("guard/{STEM}.sock"));
    let spool = dir.0.join(format!("spool/{STEM}.jsonl"));
    let mut child = Command::new(HELPER)
        .args(["check", "--socket"])
        .arg(&socket)
        .arg("--spool")
        .arg(&spool)
        .env_clear()
        .env("TAUMINUS_AGENT", key(1))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The read end closes before the deny line is written.
    drop(child.stderr.take());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&hook_input(CLEAN)).unwrap();
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(2), "{status:?}");
}

#[test]
fn a_clean_command_is_allowed_without_asking_the_desktop() {
    let broker = Broker::start(1);
    let output = broker.check(1, CLEAN).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(output.stderr.is_empty() && output.stdout.is_empty());
    let call = broker.expect("call");
    assert_eq!(call["outcome"], "allowed");
    assert_eq!(call["command"], CLEAN);
    assert!(broker.drain(Duration::from_millis(200)).is_empty());
    let (output, _dir) = broker.finish();
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn a_flagged_command_waits_for_its_answer() {
    let broker = Broker::start(1);
    let child = broker.check(1, FLAGGED);
    let held = broker.expect("held");
    assert_eq!(held["revision"], 1);
    assert_eq!(held["findings"][0]["rule"], "recursive-delete");
    // An answer for another id leaves it held.
    broker.send(&json!({"type": "answer", "id": 999, "revision": 1, "decision": "allow"}));
    thread::sleep(Duration::from_millis(300));
    broker.send(&json!({"type": "answer", "id": held["id"], "revision": 1, "decision": "allow"}));
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(broker.expect("call")["outcome"], "allowed");

    let child = broker.check(1, FLAGGED);
    let held = broker.expect("held");
    broker.send(&json!({"type": "answer", "id": held["id"], "revision": 1, "decision": "deny"}));
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).starts_with("denied-by-user: "));
    broker.finish();
}

#[test]
fn no_allow_is_given_without_its_record_queued_for_the_desktop() {
    let broker = Broker::start(1);
    broker.beat();
    broker.paused.store(true, Ordering::Release);
    // A heartbeat answer lands on the reader's current read; after it, the
    // broker's stdout fills its pipe and then its outbound queue.
    thread::sleep(Duration::from_millis(1500));
    // Only call records fill the queue from here; the loss deadline is 15 s.
    broker.stop_beating();
    let command = format!("echo {}", "a".repeat(60_000));
    let mut allowed = 0;
    let mut denied = None;
    for _ in 0..200 {
        let output = broker.check(1, &command).wait_with_output().unwrap();
        if output.status.code() == Some(0) {
            allowed += 1;
        } else {
            denied = Some(stderr(&output));
            break;
        }
    }
    // The queue holds 64 frames, so the run must end in a deny.
    let denied = denied.expect("the queue never filled");
    assert!(denied.starts_with("check-failed: "), "{denied}");
    // Resume within the broker's 1 s drain at exit and count the records.
    broker.paused.store(false, Ordering::Release);
    let records = broker
        .drain(Duration::from_secs(3))
        .into_iter()
        .filter(|frame| frame["type"] == "call" && frame["outcome"] == "allowed")
        .count();
    assert_eq!(records, allowed);
    let spool = broker.spool.clone();
    let (output, _dir) = broker.finish();
    assert_eq!(output.status.code(), Some(1));
    // The denied call's record never reached the desktop, so the broker
    // spooled it.
    let digest = Sha256::digest(command.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    let spooled: Vec<Value> = fs::read_to_string(&spool)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(spooled.len(), 1, "{spooled:?}");
    assert_eq!(spooled[0]["r"], "check-failed");
    assert_eq!(spooled[0]["d"], digest.as_str());
}

/// Takes the spool's `flock` and keeps it. The broker drains the spool at
/// bind and may still hold the lock, so this retries until `LOCK_WAIT`.
fn hold_spool_lock(spool: &Path) -> Flock<fs::File> {
    const LOCK_WAIT: Duration = Duration::from_secs(10);
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(spool.with_extension("lock"))
            .unwrap();
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return lock,
            Err((_, error)) => {
                assert!(
                    Instant::now() < deadline,
                    "the spool lock stayed busy: {error}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn a_busy_spool_delays_neither_the_denial_nor_the_socket_removal() {
    let broker = Broker::start(1);
    broker.beat();
    // Another process holds the spool's lock for the whole test, as a slow
    // home folder would hold the broker's write.
    let _lock = hold_spool_lock(&broker.spool);
    broker.paused.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(1500));
    broker.stop_beating();
    let command = format!("echo {}", "a".repeat(60_000));
    let mut taken = None;
    for _ in 0..200 {
        let started = Instant::now();
        let output = broker.check(1, &command).wait_with_output().unwrap();
        if output.status.code() != Some(0) {
            taken = Some((started.elapsed(), stderr(&output)));
            break;
        }
    }
    let (elapsed, denied) = taken.expect("the queue never filled");
    assert!(denied.starts_with("check-failed: "), "{denied}");
    // The write waits up to 1 s for the lock; the denial must not.
    assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");
    let gone = Instant::now() + Duration::from_millis(900);
    while broker.socket.exists() && Instant::now() < gone {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!broker.socket.exists(), "the socket outlived the denial");
    broker.paused.store(false, Ordering::Release);
    let (output, _dir) = broker.finish();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn an_answer_for_an_older_revision_is_rejected() {
    let broker = Broker::start(1);
    broker.send(&json!({
        "type": "policy", "revision": 2, "active": true, "allow": [], "deny": []
    }));
    broker.expect("applied");
    let child = broker.check(1, FLAGGED);
    let held = broker.expect("held");
    assert_eq!(held["revision"], 2);
    broker.send(&json!({"type": "answer", "id": held["id"], "revision": 1, "decision": "allow"}));
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).starts_with("policy-changed: "),
        "{}",
        stderr(&output)
    );
    let cancelled = broker.expect("cancelled");
    assert_eq!(cancelled["reason"], "policy-changed");
    broker.finish();
}

/// The child's output, or a failed test if it runs past `within`.
fn output_within(mut child: Child, within: Duration) -> Output {
    let deadline = Instant::now() + within;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the check still ran after {within:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn the_17th_concurrent_held_call_is_denied() {
    let broker = Broker::start(17);
    broker.beat();
    let mut children: Vec<Child> = (1..=16).map(|n| broker.check(n, FLAGGED)).collect();
    let ids: Vec<Value> = (0..16)
        .map(|_| broker.expect("held")["id"].clone())
        .collect();
    // Bounded, so a broker that holds the 17th fails here instead of after
    // the 300 s hold.
    let output = output_within(broker.check(17, FLAGGED), Duration::from_secs(20));
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).starts_with("too-many-held: "),
        "{}",
        stderr(&output)
    );
    for id in ids {
        broker.send(&json!({"type": "answer", "id": id, "revision": 1, "decision": "allow"}));
    }
    for child in children.drain(..) {
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    broker.finish();
}

#[test]
fn past_32_connections_a_check_is_refused_unread() {
    let broker = Broker::start(1);
    let idle: Vec<UnixStream> = (0..32)
        .map(|_| UnixStream::connect(&broker.socket).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(200));
    let output = broker.check(1, CLEAN).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).starts_with("broker-full: "),
        "{}",
        stderr(&output)
    );
    // Idle connections get `bad-request` at the 2 s read deadline.
    let mut first = &idle[0];
    first
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let verdict = read_frame(&mut first).unwrap();
    assert_eq!(verdict["reason"], "bad-request");
    drop(idle);
    thread::sleep(Duration::from_millis(300));
    let output = broker.check(1, CLEAN).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    broker.finish();
}

#[test]
fn a_frame_over_the_socket_limit_is_a_bad_request() {
    let broker = Broker::start(1);
    let mut stream = UnixStream::connect(&broker.socket).unwrap();
    stream
        .write_all(&(512_u32 * 1024 + 1).to_be_bytes())
        .unwrap();
    let verdict = read_frame(&mut stream).unwrap();
    assert_eq!(
        verdict,
        json!({"type": "verdict", "decision": "deny", "reason": "bad-request"})
    );
    broker.finish();
}

#[test]
fn a_missed_heartbeat_ends_the_broker_and_denies_every_call() {
    let broker = Broker::start(1);
    let start = Instant::now();
    let held = broker.check(1, FLAGGED);
    broker.expect("held");
    let error = broker.expect_within("error", Duration::from_secs(20));
    let elapsed = start.elapsed();
    assert_eq!(error["code"], "heartbeat-lost");
    assert!(
        elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(17),
        "{elapsed:?}"
    );
    let output = held.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).starts_with("no-verdict: "),
        "{}",
        stderr(&output)
    );
    let late = broker.check(1, CLEAN).wait_with_output().unwrap();
    assert_eq!(late.status.code(), Some(2));
    assert!(
        stderr(&late).contains("policy unavailable"),
        "{}",
        stderr(&late)
    );
    assert!(!broker.socket.exists());
    let (output, _dir) = broker.finish();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn the_helper_never_writes_the_command_outside_the_desktop_link() {
    let canary = "echo tg-canary-5d1e secret-token";
    let broker = Broker::start(1);
    let allowed = broker.check(1, canary).wait_with_output().unwrap();
    assert_eq!(broker.expect("call")["outcome"], "allowed");
    let flagged = format!("rm -rf /srv && {canary}");
    let child = broker.check(1, &flagged);
    let held = broker.expect("held");
    broker.send(&json!({"type": "answer", "id": held["id"], "revision": 1, "decision": "deny"}));
    let denied = child.wait_with_output().unwrap();
    let unknown = broker.check(9, canary).wait_with_output().unwrap();
    let home = broker.home.clone();
    let socket = broker.socket.clone();
    let (output, dir) = broker.finish();
    // With the broker gone, the check spools its own denial.
    let spooled = check(
        &socket,
        &home.join(format!(".local/state/tauminus/guard-spool/{STEM}.jsonl")),
        1,
        canary,
    )
    .wait_with_output()
    .unwrap();
    assert_eq!(spooled.status.code(), Some(2));
    let mut written = Vec::new();
    for out in [&allowed, &denied, &unknown, &spooled, &output] {
        written.extend_from_slice(&out.stdout);
        written.extend_from_slice(&out.stderr);
    }
    let mut stack = vec![dir.0.clone()];
    let mut files = 0;
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                files += 1;
                written.extend(fs::read(entry.path()).unwrap());
            }
        }
    }
    assert!(files >= 2, "the spool was not written");
    let text = String::from_utf8_lossy(&written);
    assert!(!text.contains("tg-canary-5d1e"), "{text}");
    assert!(!text.contains("secret-token"));
}

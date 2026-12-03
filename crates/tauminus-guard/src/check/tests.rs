// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#![allow(
    clippy::assert_is_empty,
    reason = "assert_eq! on bytes needs a typed empty slice; is_empty reads better"
)]

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::mpsc::Receiver;

use super::*;
use crate::testdir::TestDir;
use crate::wire::FrameError;

const AGENT: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "fedcba9876543210fedcba9876543210";

struct Setup {
    dir: TestDir,
    args: Args,
}

impl Setup {
    fn new() -> Self {
        let dir = TestDir::new();
        let folder = dir.path().join("guard");
        sys::create_private_dir(&folder).unwrap();
        let args = Args {
            socket: folder.join("00-11.sock"),
            spool: dir.path().join("spool/00-11.jsonl"),
            probe: false,
        };
        Self { dir, args }
    }

    /// A broker stand-in that answers one connection with `reply`, or closes
    /// it unanswered when `reply` is `None`, and hands back what it read.
    fn broker(&self, reply: Option<Reply>) -> Receiver<Result<Request, FrameError>> {
        let listener = sys::with_umask(0o177, || UnixListener::bind(&self.args.socket)).unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let request = wire::read_frame(&mut &stream, SOCKET_FRAME)
                .and_then(|body| wire::parse::<Request>(&body));
            if let Some(reply) = reply {
                wire::write_frame(&mut &stream, &reply, SOCKET_FRAME).unwrap();
            }
            send.send(request).unwrap();
        });
        receive
    }

    fn run(&self, input: &str, env: &Env) -> Outcome {
        run(&self.args, Cursor::new(input.as_bytes().to_vec()), env)
    }

    fn spooled(&self) -> Vec<String> {
        fs::read_to_string(&self.args.spool)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn env() -> Env {
    Env {
        agent: Some(AGENT.to_owned()),
        session: Session::Set(SESSION.to_owned()),
    }
}

fn input(command: &str) -> String {
    serde_json::json!({
        "session_id": "x",
        "cwd": "/srv/app",
        "tool_name": "Bash",
        "tool_input": {"command": command, "description": "d"},
    })
    .to_string()
}

#[test]
fn no_socket_denies_within_two_seconds_and_spools() {
    let setup = Setup::new();
    let start = Instant::now();
    let outcome = setup.run(&input("ls"), &env());
    assert_eq!(outcome, Outcome::Deny(Reason::NoBroker));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(Reason::NoBroker.sentence().contains("policy unavailable"));
    let lines = setup.spooled();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("\"r\":\"no-broker\""));
    assert!(lines[0].contains(AGENT));
}

#[test]
fn a_stalled_spool_write_delays_the_denial_by_the_write_budget_at_most() {
    let setup = Setup::new();
    let (_hold, stuck) = mpsc::channel::<()>();
    let started = Instant::now();
    let outcome = run_with(
        &setup.args,
        Cursor::new(input("ls").into_bytes()),
        &env(),
        lookup,
        move |_, _| {
            // A hung folder: it returns after 4 s, long after the budget.
            let _ = stuck.recv_timeout(Duration::from_secs(4));
        },
    );
    let waited = started.elapsed();
    assert_eq!(outcome, Outcome::Deny(Reason::NoBroker));
    assert!(waited >= SPOOL_WRITE, "{waited:?}");
    assert!(
        waited < SPOOL_WRITE + Duration::from_millis(700),
        "{waited:?}"
    );
    assert!(waited < Duration::from_secs(2));
}

/// A lookup on a slow folder that ends with no socket.
#[expect(
    clippy::disallowed_methods,
    reason = "a thread that stands in for a slow folder"
)]
fn slow_and_missing(_: &Path, _: u32) -> Result<(), Reason> {
    thread::sleep(Duration::from_millis(1800));
    Err(Reason::NoBroker)
}

/// A lookup that does not return within the test.
#[expect(
    clippy::disallowed_methods,
    reason = "a thread that stands in for a stuck folder"
)]
#[expect(clippy::unnecessary_wraps, reason = "the type of a lookup")]
fn stuck(_: &Path, _: u32) -> Result<(), Reason> {
    thread::sleep(Duration::from_secs(6));
    Ok(())
}

/// The whole check, input read to exit, with a spool write that never ends.
fn timed(find: Lookup) -> (Outcome, Duration) {
    let setup = Setup::new();
    let (_hold, busy) = mpsc::channel::<()>();
    let started = Instant::now();
    let outcome = run_with(
        &setup.args,
        Cursor::new(input("ls").into_bytes()),
        &env(),
        find,
        move |_, _| {
            let _ = busy.recv_timeout(Duration::from_secs(8));
        },
    );
    (outcome, started.elapsed())
}

#[test]
fn a_slow_missing_socket_lookup_and_a_busy_spool_still_end_by_two_seconds() {
    let (outcome, total) = timed(slow_and_missing);
    assert_eq!(outcome, Outcome::Deny(Reason::NoBroker));
    // The lookup used 1.8 s; the spool gets the 0.2 s that are left, not a
    // fresh second.
    assert!(total >= Duration::from_millis(1800), "{total:?}");
    assert!(total < CONNECT + Duration::from_millis(300), "{total:?}");
}

#[test]
fn a_lookup_that_never_returns_is_cut_at_the_connect_deadline() {
    let (outcome, total) = timed(stuck);
    assert_eq!(outcome, Outcome::Deny(Reason::ConnectTimeout));
    assert!(total >= CONNECT, "{total:?}");
    assert!(total < CONNECT + Duration::from_millis(300), "{total:?}");
}

#[test]
fn a_spool_write_that_finishes_ends_the_wait_at_once() {
    let setup = Setup::new();
    let started = Instant::now();
    let outcome = run_with(
        &setup.args,
        Cursor::new(input("ls").into_bytes()),
        &env(),
        lookup,
        |_, _| {},
    );
    assert_eq!(outcome, Outcome::Deny(Reason::NoBroker));
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn an_allow_verdict_allows_and_the_request_carries_the_call() {
    let setup = Setup::new();
    let read = setup.broker(Some(Reply::allow()));
    assert_eq!(setup.run(&input("git status"), &env()), Outcome::Allow);
    let Ok(Request::Check {
        protocol,
        agent,
        session,
        cwd,
        command,
    }) = read.recv().unwrap()
    else {
        panic!("not a check");
    };
    assert_eq!(protocol, Num(PROTOCOL));
    assert_eq!(agent, Key::new(AGENT).unwrap());
    assert_eq!(session, Key::new(SESSION));
    assert_eq!((cwd.as_str(), command.as_str()), ("/srv/app", "git status"));
    assert!(setup.spooled().is_empty());
}

#[test]
fn an_unset_session_is_sent_as_null() {
    let setup = Setup::new();
    let read = setup.broker(Some(Reply::allow()));
    let env = Env {
        session: Session::Unset,
        ..env()
    };
    assert_eq!(setup.run(&input("ls"), &env), Outcome::Allow);
    assert!(matches!(
        read.recv().unwrap(),
        Ok(Request::Check { session: None, .. })
    ));
}

#[test]
fn a_broker_deny_is_passed_on_and_not_spooled() {
    let setup = Setup::new();
    let _read = setup.broker(Some(Reply::deny(Reason::DeniedByUser)));
    assert_eq!(
        setup.run(&input("rm -rf /srv"), &env()),
        Outcome::Deny(Reason::DeniedByUser)
    );
    assert!(setup.spooled().is_empty());
}

#[test]
fn broker_full_is_spooled() {
    let setup = Setup::new();
    let _read = setup.broker(Some(Reply::deny(Reason::BrokerFull)));
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::BrokerFull)
    );
    assert_eq!(setup.spooled().len(), 1);
}

#[test]
fn replies_that_do_not_say_allow_deny() {
    let odd = [
        Reply::Verdict {
            decision: Choice::Allow,
            reason: Text::new("check-failed".to_owned()).unwrap(),
        },
        Reply::Verdict {
            decision: Choice::Deny,
            reason: Text::new("made-up".to_owned()).unwrap(),
        },
        // A reason only the check gives.
        Reply::deny(Reason::NoBroker),
    ];
    for reply in odd {
        let setup = Setup::new();
        let _read = setup.broker(Some(reply.clone()));
        assert_eq!(
            setup.run(&input("ls"), &env()),
            Outcome::Deny(Reason::NoVerdict),
            "{reply:?}"
        );
    }
    let setup = Setup::new();
    let _read = setup.broker(None);
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::NoVerdict)
    );
    assert_eq!(setup.spooled().len(), 1);
}

#[test]
fn a_silent_broker_denies_at_the_total_deadline() {
    let setup = Setup::new();
    let _listener = sys::with_umask(0o177, || UnixListener::bind(&setup.args.socket)).unwrap();
    let request = Request::Probe {
        protocol: Num(PROTOCOL),
        agent: Key::new(AGENT).unwrap(),
        session: None,
    };
    let start = Instant::now();
    let outcome = ask(
        &setup.args.socket,
        &request,
        start + CONNECT,
        start + Duration::from_millis(300),
        lookup,
    );
    assert_eq!(outcome, Err(Reason::NoVerdict));
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn unsafe_folders_and_sockets_are_refused_before_connecting() {
    let setup = Setup::new();
    let folder = setup.args.socket.parent().unwrap();
    let _listener = sys::with_umask(0o177, || UnixListener::bind(&setup.args.socket)).unwrap();
    fs::set_permissions(&setup.args.socket, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::WrongSocketOwner)
    );
    fs::set_permissions(&setup.args.socket, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(folder, fs::Permissions::from_mode(0o750)).unwrap();
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::FolderUnsafe)
    );
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&setup.args.socket).unwrap();
    fs::write(&setup.args.socket, b"").unwrap();
    fs::set_permissions(&setup.args.socket, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::WrongSocketOwner)
    );
    fs::remove_file(&setup.args.socket).unwrap();
    fs::remove_dir(folder).unwrap();
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::NoBroker)
    );
    let relative = Args {
        socket: "guard/00-11.sock".into(),
        ..setup.args.clone()
    };
    assert_eq!(
        run(&relative, Cursor::new(input("ls").into_bytes()), &env()),
        Outcome::Deny(Reason::FolderUnsafe)
    );
}

#[test]
fn a_socket_nobody_listens_on_is_broker_gone() {
    let setup = Setup::new();
    drop(sys::with_umask(0o177, || UnixListener::bind(&setup.args.socket)).unwrap());
    assert_eq!(
        setup.run(&input("ls"), &env()),
        Outcome::Deny(Reason::BrokerGone)
    );
}

#[test]
fn bad_input_and_environment_deny_before_any_connection() {
    let setup = Setup::new();
    let cases = [
        ("not json".to_owned(), env(), Reason::BadInput),
        (r#"{"cwd":"/"}"#.to_owned(), env(), Reason::BadInput),
        (
            r#"{"cwd":"/","tool_input":{"command":"a"},"cwd":"/x"}"#.to_owned(),
            env(),
            Reason::BadInput,
        ),
        (input(&"x".repeat(MAX_COMMAND + 1)), env(), Reason::TooLong),
        (
            input("ls").replace("/srv/app", &"d".repeat(MAX_CWD + 1)),
            env(),
            Reason::TooLong,
        ),
        (input("ls"), Env::default(), Reason::NoAgent),
        (
            input("ls"),
            Env {
                agent: Some(AGENT.to_uppercase()),
                ..env()
            },
            Reason::NoAgent,
        ),
        (
            input("ls"),
            Env {
                session: Session::Set("abc".to_owned()),
                ..env()
            },
            Reason::BadSession,
        ),
        (
            input("ls"),
            Env {
                session: Session::NotText,
                ..env()
            },
            Reason::BadSession,
        ),
    ];
    for (text, env, reason) in cases {
        assert_eq!(setup.run(&text, &env), Outcome::Deny(reason), "{reason:?}");
    }
    assert_eq!(setup.spooled().len(), 9);
}

#[test]
fn input_past_one_mib_is_bad_input() {
    let setup = Setup::new();
    let padding = " ".repeat(MAX_INPUT);
    assert_eq!(
        setup.run(&format!("{}{padding}", input("ls")), &env()),
        Outcome::Deny(Reason::BadInput)
    );
}

#[test]
fn input_that_never_ends_denies_at_the_deadline() {
    struct Endless;
    impl Read for Endless {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            thread::park();
            Ok(0)
        }
    }
    let start = Instant::now();
    assert_eq!(
        read_input(Endless, start + Duration::from_millis(200)),
        None
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_probe_sends_no_command_and_is_never_spooled() {
    let setup = Setup::new();
    let args = Args {
        probe: true,
        ..setup.args.clone()
    };
    assert_eq!(
        run(&args, Cursor::new(Vec::new()), &env()),
        Outcome::Deny(Reason::NoBroker)
    );
    assert!(setup.spooled().is_empty());
    let read = setup.broker(Some(Reply::allow()));
    assert_eq!(run(&args, Cursor::new(Vec::new()), &env()), Outcome::Allow);
    assert!(matches!(read.recv().unwrap(), Ok(Request::Probe { .. })));
    drop(setup.dir);
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard`: the helper that guards agent tool calls on a host
//! (ADR 0045). One binary with three modes:
//!
//! - `broker --socket <path>`: started by the desktop over SSH, holds the
//!   policy snapshot and answers checks on a Unix socket.
//! - `check --socket <path> --spool <path> [--probe]`: what a pre-tool hook
//!   runs. Exit 0 allows and prints nothing; exit 2 denies and prints
//!   `<code>: <sentence>` on stderr.
//! - `version`: prints the helper version and the protocol number.
//!
//! No mode prints a command, a working directory or a frame.

#[cfg(unix)]
mod broker;
#[cfg(unix)]
mod check;
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "off Unix the helper only denies; the rest of the reasons are unused"
    )
)]
mod reason;
#[cfg(unix)]
mod spool;
#[cfg(unix)]
mod sys;
#[cfg(all(test, unix))]
mod testdir;
#[cfg(unix)]
mod wire;

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

/// Exit code of a denied check, which hooks read as "block".
const DENY: u8 = 2;
/// Exit code of a usage error.
const USAGE: u8 = 64;

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Broker {
        socket: PathBuf,
    },
    Check {
        socket: PathBuf,
        spool: PathBuf,
        probe: bool,
    },
    Version,
}

/// Parses the arguments after the program name. Every flag is required at
/// most once; anything unknown is an error.
fn parse(args: impl IntoIterator<Item = OsString>) -> Option<Mode> {
    let mut args = args.into_iter();
    let mode = args.next()?;
    let mut socket = None;
    let mut spool = None;
    let mut probe = false;
    while let Some(flag) = args.next() {
        match flag.to_str()? {
            "--socket" if socket.is_none() => socket = Some(PathBuf::from(args.next()?)),
            "--spool" if spool.is_none() => spool = Some(PathBuf::from(args.next()?)),
            "--probe" if !probe => probe = true,
            _ => return None,
        }
    }
    match mode.to_str()? {
        "broker" if spool.is_none() && !probe => Some(Mode::Broker { socket: socket? }),
        "check" => Some(Mode::Check {
            socket: socket?,
            spool: spool?,
            probe,
        }),
        "version" if socket.is_none() && spool.is_none() && !probe => Some(Mode::Version),
        _ => None,
    }
}

/// Writes one line and ignores a failed write. A hook runner that closed
/// stderr or stdout must not turn a deny into a panic: `eprintln!` panics
/// on a failed write, and a second panic in the hook aborts.
fn say(mut out: impl Write, line: fmt::Arguments<'_>) {
    let _ = writeln!(out, "{line}");
}

fn main() -> ExitCode {
    // A panic message may quote a value; print a fixed line instead. In
    // `check` a panic exits non-zero, which the hook reads as a deny.
    std::panic::set_hook(Box::new(|_| {
        say(
            io::stderr(),
            format_args!("check-failed: the guard helper stopped on an internal error"),
        );
    }));
    let Some(mode) = parse(std::env::args_os().skip(1)) else {
        say(
            io::stderr(),
            format_args!(
                "usage: tauminus-guard broker --socket <path>\n       \
                 tauminus-guard check --socket <path> --spool <path> [--probe]\n       \
                 tauminus-guard version"
            ),
        );
        return ExitCode::from(USAGE);
    };
    run(mode)
}

#[cfg(unix)]
fn run(mode: Mode) -> ExitCode {
    match mode {
        Mode::Version => {
            say(
                io::stdout(),
                format_args!(
                    "tauminus-guard {} protocol {}",
                    env!("CARGO_PKG_VERSION"),
                    wire::PROTOCOL
                ),
            );
            ExitCode::SUCCESS
        }
        Mode::Broker { socket } => {
            let code = broker::run(&socket);
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Mode::Check {
            socket,
            spool,
            probe,
        } => {
            let env = check::Env {
                agent: std::env::var_os("TAUMINUS_AGENT").and_then(|v| v.into_string().ok()),
                session: match std::env::var_os("TAUMINUS_SESSION").map(OsString::into_string) {
                    None => check::Session::Unset,
                    Some(Ok(text)) => check::Session::Set(text),
                    Some(Err(_)) => check::Session::NotText,
                },
            };
            let args = check::Args {
                socket,
                spool,
                probe,
            };
            match check::run(&args, io::stdin(), &env) {
                check::Outcome::Allow => ExitCode::SUCCESS,
                check::Outcome::Deny(reason) => {
                    say(
                        io::stderr(),
                        format_args!("{}: {}", reason.id(), reason.sentence()),
                    );
                    ExitCode::from(DENY)
                }
            }
        }
    }
}

/// The helper runs on Linux and macOS hosts only. Elsewhere every check
/// denies.
#[cfg(not(unix))]
#[expect(
    clippy::needless_pass_by_value,
    reason = "the same signature as the Unix version"
)]
fn run(mode: Mode) -> ExitCode {
    match mode {
        Mode::Version => {
            say(
                io::stdout(),
                format_args!("tauminus-guard {} protocol 1", env!("CARGO_PKG_VERSION")),
            );
            ExitCode::SUCCESS
        }
        Mode::Broker { .. } => ExitCode::from(1),
        Mode::Check { .. } => {
            let reason = reason::Reason::CheckFailed;
            say(
                io::stderr(),
                format_args!("{}: {}", reason.id(), reason.sentence()),
            );
            ExitCode::from(DENY)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Option<Mode> {
        parse(list.iter().map(OsString::from))
    }

    #[test]
    fn modes_parse_with_their_flags_only() {
        assert_eq!(args(&["version"]), Some(Mode::Version));
        assert_eq!(
            args(&["broker", "--socket", "/s"]),
            Some(Mode::Broker {
                socket: "/s".into()
            })
        );
        assert_eq!(
            args(&["check", "--spool", "/p", "--socket", "/s", "--probe"]),
            Some(Mode::Check {
                socket: "/s".into(),
                spool: "/p".into(),
                probe: true
            })
        );
        for bad in [
            &[][..],
            &["broker"],
            &["broker", "--socket"],
            &["broker", "--socket", "/s", "--socket", "/t"],
            &["broker", "--socket", "/s", "--probe"],
            &["check", "--socket", "/s"],
            &[
                "check", "--socket", "/s", "--spool", "/p", "--probe", "--probe",
            ],
            &["check", "--socket", "/s", "--spool", "/p", "-x"],
            &["version", "--socket", "/s"],
            &["other"],
        ] {
            assert_eq!(args(bad), None, "{bad:?}");
        }
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The publication rule over every cell of (step exit) x (fresh probe) x (cancel): what is
//! stored and what the dialog shows. The expectations are written here from the rule's
//! statement ("store only after every command exited 0 and the fresh probe found a valid
//! version, while the run is still claimed"), not by calling it.

use super::*;

#[derive(Clone, Copy, Debug)]
enum Exit {
    Zero,
    Nonzero,
    CannotStart,
}

#[derive(Clone, Copy, Debug)]
enum Probe {
    Absent,
    Valid,
    TooOld,
    InvalidOutput,
    Unreachable,
    TimedOut,
}

const EXITS: [Exit; 3] = [Exit::Zero, Exit::Nonzero, Exit::CannotStart];
const PROBES: [Probe; 6] = [
    Probe::Absent,
    Probe::Valid,
    Probe::TooOld,
    Probe::InvalidOutput,
    Probe::Unreachable,
    Probe::TimedOut,
];

fn runtimes(probe: Probe) -> Result<&'static str, ExecError> {
    match probe {
        Probe::Absent => Ok(""),
        Probe::Valid => Ok(TMUX_34),
        Probe::TooOld => Ok("found\ttmux\t/usr/bin/tmux\ttmux 3.0a\u{1f}0\u{1f}\tunknown\tno\n"),
        Probe::InvalidOutput => {
            Ok("found\ttmux\t/usr/bin/tmux\ttmux garbage\u{1f}0\u{1f}\tunknown\tno\n")
        }
        Probe::Unreachable => Err(ExecError::Unreachable("gone".into())),
        Probe::TimedOut => Err(ExecError::TimedOut),
    }
}

/// Expected outcome kind, whether the inventory is stored, and the diagnosis line the log
/// carries, for a run that was not cancelled.
fn expected(exit: Exit, probe: Probe) -> (&'static str, bool, bool) {
    match (exit, probe) {
        (Exit::Zero, Probe::Valid) => ("succeeded", true, false),
        (Exit::Zero, Probe::TooOld) => ("tooOld", true, false),
        (Exit::Zero, Probe::Absent) | (Exit::Nonzero | Exit::CannotStart, _) => {
            ("failed", false, true)
        }
        (Exit::Zero, _) => ("checkFailed", false, true),
    }
}

fn kind(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Succeeded { .. } => "succeeded",
        Outcome::TooOld { .. } => "tooOld",
        Outcome::ServerTooOld { .. } => "serverTooOld",
        Outcome::CheckFailed => "checkFailed",
        Outcome::Failed { .. } => "failed",
        Outcome::Interrupted(_) => "interrupted",
        Outcome::Rejected(_) => "rejected",
    }
}

fn script(exit: Exit) -> impl Fn(&[String]) -> Reply + Send + Sync + 'static {
    move |words| {
        let install = words.iter().any(|w| w == "install");
        match exit {
            Exit::Zero => Reply::Exit(0, "ok\n"),
            Exit::Nonzero if install => Reply::Exit(100, "dpkg: error processing package tmux\n"),
            Exit::CannotStart if install => Reply::SpawnFails,
            _ => Reply::Exit(0, ""),
        }
    }
}

#[tokio::test]
async fn every_cell_of_exit_status_by_fresh_probe_stores_only_after_a_verified_success() {
    for exit in EXITS {
        for probe in PROBES {
            let r = rig(FACTS_APT_USER).checked().await;
            let before = locked(&r.store.inventory).clone();
            r.host.on_step(script(exit));
            r.host.set_runtimes(runtimes(probe));
            let status = r.install().await;
            let (want, stored, diagnosed) = expected(exit, probe);
            let cell = format!("{exit:?} x {probe:?}");
            let outcome = status.outcome.as_ref().expect("ended");
            assert_eq!(kind(&outcome.outcome), want, "{cell}");
            // What the dialog shows: ready only for a verified success, retry for the rest.
            assert_eq!(status.ready, want == "succeeded", "{cell}");
            assert_eq!(outcome.retry, want != "succeeded", "{cell}");
            // What is persisted.
            let after = locked(&r.store.inventory).clone();
            if stored {
                assert_ne!(after, before, "{cell}: a verified result is stored");
                assert!(r.tmux_in_inventory().is_some(), "{cell}");
            } else {
                assert_eq!(after, before, "{cell}: nothing is stored");
                assert_eq!(r.tmux_in_inventory(), None, "{cell}");
            }
            // The diagnosis line, never a stored fact.
            assert_eq!(
                status.log.contains("The check after this run"),
                diagnosed,
                "{cell}"
            );
            // The install action is still offered when nothing was stored, and a retry plans.
            if !stored {
                assert_eq!(r.installs.dismiss(&r.web), Ok(()), "{cell}");
                // The package manager may have left a usable tmux behind. The inventory does
                // not list it, so the retry re-plans from a fresh probe, is not refused as
                // already installed, and says it completes the package.
                r.host
                    .set_facts(&format!("{FACTS_APT_USER}tmux\t/usr/bin/tmux\towned\n"));
                let retry = r.plan().await.unwrap_or_else(|e| panic!("{cell}: {e:?}"));
                assert!(retry.changes.contains("completes a package"), "{cell}");
            }
            // A cancel after the end finds nothing to stop, and changes nothing.
            if stored {
                assert_eq!(
                    r.installs.cancel(&r.web),
                    Err(Refusal::NothingToCancel),
                    "{cell}"
                );
                assert_eq!(
                    r.installs.status(&r.web).ready,
                    want == "succeeded",
                    "{cell}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_cancel_before_the_result_is_written_stores_nothing_in_every_probe_cell() {
    for probe in PROBES {
        let r = rig(FACTS_APT_USER).checked().await;
        let before = locked(&r.store.inventory).clone();
        r.host.set_runtimes(runtimes(probe));
        // The cancel lands while the fresh check is read, before the decision to store.
        let installs = Arc::clone(&r.installs);
        let web = r.web.clone();
        let armed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&armed);
        r.host.on_step(move |_| {
            flag.store(true, Ordering::SeqCst);
            Reply::Exit(0, "")
        });
        r.host.during_runtimes(move || {
            if armed.swap(false, Ordering::SeqCst) {
                installs.cancel(&web).unwrap();
            }
        });
        let status = r.install().await;
        let cell = format!("{probe:?}");
        assert_eq!(
            status.outcome.as_ref().map(|o| kind(&o.outcome)),
            Some("interrupted"),
            "{cell}"
        );
        assert!(!status.ready, "{cell}");
        assert_eq!(
            *locked(&r.store.inventory),
            before,
            "{cell}: a cancelled run stores nothing"
        );
    }
}

#[tokio::test]
async fn a_cancel_while_the_result_is_being_written_is_refused() {
    let r = rig(FACTS_APT_USER).checked().await;
    r.host.set_runtimes(Ok(TMUX_34));
    let installs = Arc::clone(&r.installs);
    let web = r.web.clone();
    let answer = Arc::new(Mutex::new(None));
    let record = Arc::clone(&answer);
    let armed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&armed);
    r.host.on_step(move |_| {
        flag.store(true, Ordering::SeqCst);
        Reply::Exit(0, "")
    });
    // The cancel arrives at the moment the inventory is written.
    r.store.during_put(move || {
        if armed.swap(false, Ordering::SeqCst) {
            *locked(&record) = Some(installs.cancel(&web));
        }
    });
    let status = r.install().await;
    assert_eq!(*locked(&answer), Some(Err(Refusal::Finishing)));
    assert!(status.ready);
    assert_eq!(r.tmux_in_inventory().as_deref(), Some("3.4"));
}

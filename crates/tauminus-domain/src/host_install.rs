// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The rules of installing a runtime on a host (ADR 0043), with no I/O.
//!
//! Everything a person is told about an install comes from the closed sets of this module:
//! [`Refusal`] (nothing ran), [`Outcome`] (something ran or was tried). Each has a fixed
//! message, so no text a host printed can become a reason.
//!
//! [`Phase`] is the state of the install slot of one host. Its invariants hold for every
//! order of events, and the tests walk all orders up to a fixed length:
//!
//! 1. One install per host at a time: a slot is in one phase, and `Running` refuses a new offer.
//! 2. A plan is claimed once. `Claim` succeeds only from `Offered` with the same plan id and
//!    the same endpoint binding, and moves to `Running`. A claimed plan is never offered again.
//! 3. A result applies only to the run it belongs to. `Finish` is accepted only from `Running`
//!    with the same plan id and binding. A stale result (an older plan, an older binding, a
//!    run that was cancelled) leaves the phase as it is.
//! 4. Success is reachable only through `Finish` with [`Outcome::Succeeded`] from `Running`.
//!    A cancel, a refusal, a rejection or a stale event never produces it.
//! 5. `Cancel` of a running install, a deadline and a lost link move it to `Stopping`. The slot
//!    stays held there: no offer, no claim, no second install on the host. `Settled` with
//!    `confirmed` (the installer is gone) ends it as interrupted. Without confirmation it
//!    becomes `Unconfirmed`, which holds the slot as well, until a later `Settled` confirms or
//!    the app restarts. Nothing reads as success or frees the slot while a child may be alive.
//! 6. A phase other than `Ended` with `Succeeded` is never ready: [`Phase::is_ready`].

use std::fmt;

/// What a person can ask to install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallRuntime {
    Tmux,
    /// No package-manager source is known (ADR 0043, ADR 0044): always refused.
    HerdrCore,
}

impl InstallRuntime {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::HerdrCore => "herdr-core",
        }
    }

    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        [Self::Tmux, Self::HerdrCore]
            .into_iter()
            .find(|r| r.id() == id)
    }
}

/// A package manager the install table of ADR 0043 names, and that this version can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageManager {
    Apt,
    Dnf,
    Yum,
    Zypper,
    Apk,
    Pacman,
    Pkg,
    Port,
}

impl PackageManager {
    /// Every manager, in the order the probe looks for them.
    pub const ALL: [Self; 8] = [
        Self::Apt,
        Self::Dnf,
        Self::Yum,
        Self::Zypper,
        Self::Apk,
        Self::Pacman,
        Self::Pkg,
        Self::Port,
    ];

    /// The program name looked up on the host.
    #[must_use]
    pub const fn program(self) -> &'static str {
        match self {
            Self::Apt => "apt-get",
            Self::Dnf => "dnf",
            Self::Yum => "yum",
            Self::Zypper => "zypper",
            Self::Apk => "apk",
            Self::Pacman => "pacman",
            Self::Pkg => "pkg",
            Self::Port => "port",
        }
    }

    #[must_use]
    pub fn from_program(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.program() == name)
    }

    /// What the dialog says the command changes besides the package.
    #[must_use]
    pub const fn changes(self) -> &'static str {
        match self {
            Self::Apt => {
                "Refreshes the package index, then installs tmux and the dependencies apt-get resolves for it."
            }
            Self::Dnf
            | Self::Yum
            | Self::Zypper
            | Self::Apk
            | Self::Pacman
            | Self::Pkg
            | Self::Port => {
                "Installs tmux and the dependencies the package manager resolves for it."
            }
        }
    }

    /// The command a person runs themselves in a terminal tab, shown with every refusal that
    /// leaves the install to them.
    #[must_use]
    pub const fn manual(self) -> &'static str {
        match self {
            Self::Apt => "sudo apt-get update && sudo apt-get install tmux",
            Self::Dnf => "sudo dnf install tmux",
            Self::Yum => "sudo yum install tmux",
            Self::Zypper => "sudo zypper install tmux",
            Self::Apk => "sudo apk add tmux",
            Self::Pacman => "sudo pacman -S tmux",
            Self::Pkg => "sudo pkg install tmux",
            Self::Port => "sudo port install tmux",
        }
    }
}

/// Instructions when no manager is known.
pub const MANUAL_GENERIC: &str =
    "Install tmux with the package manager of this system, or from its source release.";

/// Instructions for Herdr Core, which has no package-manager source (ADR 0043, ADR 0044). The
/// project's own installer is printed for the person to read and run in a terminal tab. Nothing
/// here is run by Tauminus.
pub const MANUAL_HERDR: &str = "\
macOS and Linux, installs into ~/.local/bin:
curl -fsSL https://releases.herdr.dev/core/install.sh | sh

Windows: run the PowerShell installer that https://herdr.dev/core/ links.

The installer checks the archive's SHA-256 against a manifest on the same host, and \"a checksum is not an independently signed release manifest.\" Read the script before you run it.

Already installed: hc update";

/// The way to install tmux through Homebrew, for a person to run as the owner of its prefix, in a
/// terminal tab and not through `sudo`.
pub const MANUAL_HOMEBREW: &str = "brew install tmux";

/// Why nothing ran. A refusal runs no command on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A Windows host, or an OS family the table does not name.
    NoMethod,
    /// More than one Linux package manager is present: which one owns the system is unknown.
    AmbiguousManager,
    /// A Mac with Homebrew and no tmux. Tauminus does not install through Homebrew: its dry run
    /// is not side-effect free on 7.0.19, so the way is manual only (ADR 0043, amended).
    HomebrewManual,
    /// Alpine, or a host whose basic tools are multicall applets (`BusyBox`, toybox, uutils): the way
    /// is manual only. Their layouts multiply the trust surface of the privileged recovery, and
    /// supporting them is a separate piece of work (ADR 0043, amended).
    AlpineManual,
    /// A FreeBSD host: manual only. Its base shell is not dash or bash, and the safe stop path
    /// binds signals to the child through job-table semantics proven on those two shells only.
    /// Support is separate work (ADR 0043, amended).
    FreebsdManual,
    /// Herdr Core has no package-manager source.
    HerdrUnsupported,
    /// Not root, and `sudo -n` does not run without a password.
    NeedsRoot,
    /// A tmux that no package manager owns is on the host.
    ManagedOutside,
    /// The package manager or sudo is at its fixed location but that file or its directory can be
    /// changed by someone other than root, so it must not run as root.
    UntrustedProgram,
    /// A packaged tmux is already on the host.
    AlreadyInstalled,
    /// The inventory has no check of the runtimes yet, or shows a tmux the host no longer has.
    NeedsCheck,
    /// The check that tells whether an interrupted install is still going cannot run on this
    /// host: a program it needs was not found with a checked chain, or `sudo -n` does not run
    /// it. Nothing is installed that Tauminus could not afterwards stand behind.
    RecoveryUnavailable,
    /// The host or the approval changed after the plan was built.
    HostChanged,
    /// The plan is older than five minutes.
    PlanExpired,
    /// The plan was already claimed, or is not the one on offer.
    PlanGone,
    /// Another install is running on this host.
    InProgress,
    /// The link is not Connected.
    NoLiveLink,
    /// The host's facts could not be read.
    ProbeFailed,
    /// The record of earlier installs could not be read, so no install starts: one of them may
    /// still be running.
    RecordUnavailable,
    /// The prod guard of the host could not be read in time. A guard that fails denies.
    GuardUnavailable,
    /// The typed host name does not match.
    NameMismatch,
    /// Nothing to cancel.
    NothingToCancel,
    /// The install is stopping or its stop is unconfirmed: the slot is held.
    Stopping,
    /// The install is writing its result and can no longer be cancelled.
    Finishing,
    /// The result is not ready to dismiss.
    NotEnded,
    /// No install is held on this host, so there is nothing to look at again.
    NotHeld,
}

impl Refusal {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::NoMethod => "no-method",
            Self::AmbiguousManager => "ambiguous-manager",
            Self::HomebrewManual => "homebrew-manual",
            Self::AlpineManual => "alpine-manual",
            Self::FreebsdManual => "freebsd-manual",
            Self::HerdrUnsupported => "herdr-unsupported",
            Self::NeedsRoot => "needs-root",
            Self::ManagedOutside => "managed-outside",
            Self::UntrustedProgram => "untrusted-program",
            Self::AlreadyInstalled => "already-installed",
            Self::NeedsCheck => "needs-check",
            Self::RecoveryUnavailable => "recovery-unavailable",
            Self::HostChanged => "host-changed",
            Self::PlanExpired => "plan-expired",
            Self::PlanGone => "plan-gone",
            Self::InProgress => "in-progress",
            Self::NoLiveLink => "no-live-link",
            Self::ProbeFailed => "probe-failed",
            Self::RecordUnavailable => "record-unavailable",
            Self::GuardUnavailable => "guard-unavailable",
            Self::NameMismatch => "name-mismatch",
            Self::NothingToCancel => "nothing-to-cancel",
            Self::Stopping => "stopping",
            Self::Finishing => "finishing",
            Self::NotEnded => "not-ended",
            Self::NotHeld => "not-held",
        }
    }

    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NoMethod => "No supported install method for this operating system.",
            Self::AmbiguousManager => {
                "More than one package manager is present, so Tauminus cannot tell which one owns this system."
            }
            Self::HomebrewManual => {
                "Tauminus does not install through Homebrew: its install check can write to the Homebrew cache and to the install receipt of a tmux keg before anything is approved. Install tmux yourself, as the owner of the Homebrew prefix and not through sudo."
            }
            Self::AlpineManual => {
                "Tauminus does not install on Alpine Linux, or on a host whose basic tools are BusyBox or other multicall applets. Install tmux yourself in a terminal tab."
            }
            Self::FreebsdManual => {
                "Tauminus does not install on FreeBSD: its base shell is not one the safe stop path supports. Install tmux yourself in a terminal tab."
            }
            Self::HerdrUnsupported => "Herdr Core has no package-manager source to install from.",
            Self::NeedsRoot => {
                "Installing needs root, and sudo asks for a password. Run the command in a terminal tab."
            }
            Self::ManagedOutside => {
                "tmux is installed outside a package manager. Tauminus does not add a second copy."
            }
            Self::UntrustedProgram => {
                "The package manager on this host can be changed by someone other than root, so Tauminus does not run it as root. Install tmux yourself in a terminal tab."
            }
            Self::AlreadyInstalled => "tmux is already installed on this host.",
            Self::NeedsCheck => "Check the environment of this host first.",
            Self::RecoveryUnavailable => {
                "Tauminus cannot run the check that tells whether an interrupted install is still going on this host, so it does not start one. Install tmux yourself in a terminal tab."
            }
            Self::HostChanged => "The host or the approval changed since this plan was built.",
            Self::PlanExpired => "The plan is older than 5 minutes. Review it again.",
            Self::PlanGone => "This approval was already used or replaced.",
            Self::InProgress => "An install is already running on this host.",
            Self::NoLiveLink => "The host is not connected.",
            Self::ProbeFailed => "The host could not be read for the plan.",
            Self::RecordUnavailable => {
                "The record of earlier installs could not be read, so no install starts."
            }
            Self::GuardUnavailable => "The guard of this host could not be read, so nothing runs.",
            Self::NameMismatch => "The typed name does not match the host.",
            Self::NothingToCancel => "No install is running on this host.",
            Self::Stopping => {
                "The install is stopping. This host stays locked for installs until the installer is confirmed gone."
            }
            Self::Finishing => "The install is finishing and can no longer be cancelled.",
            Self::NotEnded => "The install has not ended.",
            Self::NotHeld => "No install is held on this host.",
        }
    }

    /// Whether the dialog shows the manual instructions with this refusal.
    #[must_use]
    pub const fn shows_manual(self) -> bool {
        matches!(
            self,
            Self::NoMethod
                | Self::AmbiguousManager
                | Self::HomebrewManual
                | Self::AlpineManual
                | Self::FreebsdManual
                | Self::HerdrUnsupported
                | Self::NeedsRoot
                | Self::ManagedOutside
                | Self::UntrustedProgram
                | Self::RecoveryUnavailable
        )
    }
}

/// What differed between the approved plan and the host at the claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Difference {
    Account,
    GuardPolicy,
    Inventory,
    Manager,
    Commands,
    Binding,
    /// The run could not be recorded before its first command, so nothing ran.
    Record,
    Expired,
    /// The link was gone when the claim looked.
    Link,
    /// The host could not be read again, or now refuses the install.
    Host,
    /// The run was stopped before any command was sent: nothing ran and nothing changed.
    Stopped,
}

impl Difference {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Account => "The account the commands run as changed.",
            Self::GuardPolicy => "The guard policy of the host changed.",
            Self::Inventory => "The host's check changed.",
            Self::Manager => "The package manager changed.",
            Self::Commands => "The commands changed.",
            Self::Binding => "The saved host now points elsewhere.",
            Self::Record => "The install could not be recorded, so nothing ran.",
            Self::Expired => "The plan is older than 5 minutes.",
            Self::Link => "The host is no longer connected.",
            Self::Host => "The host changed since this plan was built.",
            Self::Stopped => "The install was stopped before any command was sent.",
        }
    }
}

/// Why a started install did not end as installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailCause {
    /// The `sudo -n` step failed: sudo needs a password.
    NeedsRoot,
    /// A command of the plan exited non-zero.
    CommandFailed,
    /// Every command exited 0 and the check found no tmux.
    NotFoundAfter,
    /// A tmux that no package manager owns was on the host when a writing step was about to
    /// run. The step did not run.
    ManagedOutside,
    /// The guard of a writing step found the host's system directories, or a program of the
    /// approved command, different from what the plan approved. The step did not run.
    PathChanged,
}

impl FailCause {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NeedsRoot => "sudo needs a password, so the install did not run.",
            Self::CommandFailed => "The install command failed.",
            Self::NotFoundAfter => "The install finished but tmux is not on the host's PATH.",
            Self::ManagedOutside => {
                "A tmux that no package manager owns was found just before the install wrote a package, so that step did not run."
            }
            Self::PathChanged => {
                "The host's system directories changed since the plan, so that step did not run. Build the plan again."
            }
        }
    }
}

/// Why a started install has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    LinkLost,
    Deadline,
    Cancelled,
    HostChanged,
    /// The guard of the host or its binding changed between two commands of the plan.
    PolicyChanged,
    /// Tauminus was closed while the install ran. Found at the next start from the stored run.
    AppClosed,
    /// The next step could not be recorded, so it was not sent. The steps before it ran.
    Unrecorded,
}

impl Interruption {
    /// Every interruption.
    pub const ALL: [Self; 7] = [
        Self::LinkLost,
        Self::Deadline,
        Self::Cancelled,
        Self::HostChanged,
        Self::PolicyChanged,
        Self::AppClosed,
        Self::Unrecorded,
    ];

    /// A closed code for a store.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::LinkLost => "link-lost",
            Self::Deadline => "deadline",
            Self::Cancelled => "cancelled",
            Self::HostChanged => "host-changed",
            Self::PolicyChanged => "policy-changed",
            Self::AppClosed => "app-closed",
            Self::Unrecorded => "unrecorded",
        }
    }

    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.id() == id)
    }

    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::LinkLost => "The connection was lost during the install.",
            Self::Deadline => "The install did not finish in 10 minutes.",
            Self::Cancelled => "The install was cancelled.",
            Self::HostChanged => "The saved host changed during the install.",
            Self::PolicyChanged => {
                "The guard of the host changed during the install. The commands after that point did not run."
            }
            Self::AppClosed => "Tauminus was closed during the install.",
            Self::Unrecorded => {
                "The next step could not be recorded, so it was not sent. The steps before it ran."
            }
        }
    }
}

/// How an install ended. The version is the token the fresh check read, never the installer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Exit 0 on every command and the check found tmux at or above the minimum.
    Succeeded {
        version: String,
    },
    /// Exit 0 and the check found tmux below the minimum (3.2).
    TooOld {
        version: String,
    },
    /// The selected package is installed, but existing sessions still use the old server.
    ServerTooOld {
        version: String,
        server: String,
    },
    /// Exit 0 and the check could not say.
    CheckFailed,
    Failed {
        cause: FailCause,
        exit: Option<i32>,
    },
    Interrupted(Interruption),
    /// The host differed from the plan at the claim. No command ran.
    Rejected(Difference),
}

impl Outcome {
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded { .. })
    }

    /// A failed operation can be retried. A verified package with an older live server needs no reinstall.
    #[must_use]
    pub const fn offers_retry(&self) -> bool {
        !matches!(self, Self::Succeeded { .. } | Self::ServerTooOld { .. })
    }
}

/// An opaque plan id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlanId(String);

impl PlanId {
    #[must_use]
    pub fn new(id: String) -> Self {
        Self(id)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PlanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The login binding a plan was built under (`None` for This computer).
pub type Binding = Option<String>;

/// The install slot of one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Offered {
        plan: PlanId,
        binding: Binding,
    },
    Running {
        plan: PlanId,
        binding: Binding,
    },
    /// A stop was asked and the installer is not yet known to be gone. The slot is held.
    Stopping {
        plan: PlanId,
        binding: Binding,
        why: Interruption,
    },
    /// The stop was not confirmed within its bound. The slot stays held until a later
    /// confirmation or an app restart.
    Unconfirmed {
        plan: PlanId,
        binding: Binding,
        why: Interruption,
    },
    Ended {
        plan: PlanId,
        outcome: Outcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Offer {
        plan: PlanId,
        binding: Binding,
    },
    Claim {
        plan: PlanId,
        binding: Binding,
    },
    Finish {
        plan: PlanId,
        binding: Binding,
        outcome: Outcome,
    },
    /// The run must end without a result: its deadline passed or its link was lost.
    Stop {
        plan: PlanId,
        why: Interruption,
    },
    /// The stop was checked. `confirmed` is true when the installer is known to be gone.
    Settled {
        plan: PlanId,
        confirmed: bool,
    },
    Cancel,
    Dismiss,
}

impl Phase {
    /// Applies an event. `Err` leaves the phase exactly as it was, except that a claim under
    /// a changed binding ends the offered plan as rejected: a claimed plan is never reopened.
    pub fn apply(&mut self, event: Event) -> Result<(), Refusal> {
        match (&*self, event) {
            (phase, Event::Offer { .. }) if phase.holds_slot() => Err(Refusal::InProgress),
            (_, Event::Offer { plan, binding }) => {
                *self = Self::Offered { plan, binding };
                Ok(())
            }
            (
                Self::Offered {
                    plan: offered,
                    binding: offered_binding,
                },
                Event::Claim { plan, binding },
            ) if *offered == plan => {
                if *offered_binding == binding {
                    *self = Self::Running { plan, binding };
                    Ok(())
                } else {
                    *self = Self::Ended {
                        plan,
                        outcome: Outcome::Rejected(Difference::Binding),
                    };
                    Err(Refusal::HostChanged)
                }
            }
            (phase, Event::Claim { plan, .. })
                if phase.holds_slot() && phase.plan() != Some(&plan) =>
            {
                Err(Refusal::InProgress)
            }
            (
                Self::Running {
                    plan: running,
                    binding: running_binding,
                },
                Event::Finish {
                    plan,
                    binding,
                    outcome,
                },
            ) if *running == plan && *running_binding == binding => {
                *self = Self::Ended { plan, outcome };
                Ok(())
            }
            (Self::Running { plan, binding }, Event::Stop { plan: stopped, why })
                if *plan == stopped =>
            {
                *self = Self::Stopping {
                    plan: stopped,
                    binding: binding.clone(),
                    why,
                };
                Ok(())
            }
            (Self::Running { plan, binding }, Event::Cancel) => {
                *self = Self::Stopping {
                    plan: plan.clone(),
                    binding: binding.clone(),
                    why: Interruption::Cancelled,
                };
                Ok(())
            }
            (
                Self::Stopping { plan, why, binding } | Self::Unconfirmed { plan, why, binding },
                Event::Settled {
                    plan: settled,
                    confirmed,
                },
            ) if *plan == settled => {
                *self = if confirmed {
                    Self::Ended {
                        plan: settled,
                        outcome: Outcome::Interrupted(*why),
                    }
                } else {
                    Self::Unconfirmed {
                        plan: settled,
                        binding: binding.clone(),
                        why: *why,
                    }
                };
                Ok(())
            }
            (Self::Stopping { .. } | Self::Unconfirmed { .. }, Event::Cancel) => {
                Err(Refusal::Stopping)
            }
            (
                _,
                Event::Claim { .. }
                | Event::Finish { .. }
                | Event::Stop { .. }
                | Event::Settled { .. },
            ) => Err(Refusal::PlanGone),
            (Self::Offered { .. }, Event::Cancel) | (Self::Ended { .. }, Event::Dismiss) => {
                *self = Self::Idle;
                Ok(())
            }
            (_, Event::Cancel) => Err(Refusal::NothingToCancel),
            (_, Event::Dismiss) => Err(Refusal::NotEnded),
        }
    }

    /// Whether the runtime is ready because of this install: only a verified success.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(
            self,
            Self::Ended {
                outcome: Outcome::Succeeded { .. },
                ..
            }
        )
    }

    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// Whether a command of this plan may still be alive on the host: the slot is held.
    #[must_use]
    pub const fn holds_slot(&self) -> bool {
        matches!(
            self,
            Self::Running { .. } | Self::Stopping { .. } | Self::Unconfirmed { .. }
        )
    }

    fn plan(&self) -> Option<&PlanId> {
        match self {
            Self::Running { plan, .. }
            | Self::Stopping { plan, .. }
            | Self::Unconfirmed { plan, .. } => Some(plan),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One agent pane's screen and what it shows, with no I/O: the worker in
//! [`crate::tap`] feeds it and asks when to evaluate.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tauminus_app::ports::{PaneSignal, RuleRef};
use tauminus_domain::TerminalSize;
use tauminus_domain::agent_status::{Evidence, HostTime, ScreenReport, Stamp};
use tauminus_domain::osc_status::{OscScanner, OscSignal, StatusState};
use tokio::time::Instant;

use crate::rules::{MAX_ROWS, RuleSet, Verdict};
use crate::screen::{Screen, Tail};

/// Screen rules run at most this often per pane.
pub const EVALUATE_EVERY: Duration = Duration::from_millis(100);

/// Report numbers, shared by every pane: strictly increasing within each
/// source as the domain asks, and across watches of the same pane.
#[derive(Debug)]
pub struct Sequence(AtomicU64);

impl Sequence {
    /// Starts at `first`. Seeded from the wall clock in microseconds, a
    /// restarted app numbers above the reports of the one before.
    pub fn new(first: u64) -> Self {
        Self(AtomicU64::new(first))
    }

    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}

/// The rule outcome last reported, so a screen that still shows the same
/// thing reports nothing more.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    rule: RuleRef,
    report: ScreenReport,
}

/// A pane's screen model: the grid, the OSC scanner, and when screen rules
/// next run.
///
/// Memory: the grid (see [`Screen`]) plus a [`Tail`] of at most 24 rows of
/// the pane's width.
#[derive(Debug)]
pub struct PaneScreen {
    /// The agent this pane runs, which an OSC 7501 report must name.
    agent: Box<str>,
    screen: Screen,
    osc: OscScanner,
    tail: Tail,
    sequence: Arc<Sequence>,
    /// Output, a resize or new rules since the last evaluation.
    dirty: bool,
    last_evaluated: Option<Instant>,
    reported: Option<Outcome>,
}

impl PaneScreen {
    /// A pane running `agent`, the id its OSC 7501 reports carry in `app`.
    pub fn new(size: TerminalSize, agent: &str, sequence: Arc<Sequence>) -> Self {
        Self {
            agent: agent.into(),
            screen: Screen::new(size),
            osc: OscScanner::new(),
            tail: Tail::default(),
            sequence,
            dirty: true,
            last_evaluated: None,
            reported: None,
        }
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    fn stamp(&self, at: HostTime) -> Stamp {
        Stamp {
            seq: self.sequence.next(),
            at,
        }
    }

    /// Reads output. Of the OSC 7501 reports in one chunk, the last turn end
    /// (`done` or `error`) and the last report come back, in output order:
    /// the turn end is kept even when a later report, such as `idle`, follows
    /// it in the same chunk. OSC 9, OSC 777 and BEL in one chunk come back as
    /// one weak report. So a chunk gives at most two OSC 7501 signals and one
    /// weak signal, however many sequences it holds. O(n) for n bytes plus
    /// the grid work the bytes ask for.
    ///
    /// An OSC 7501 report whose `app` is missing or names another agent is
    /// dropped. Any program in the pane can write the sequence, such as a
    /// file the agent prints or a command it runs; both built-in agents send
    /// their own id. Output that copies the agent's own id still passes.
    pub fn feed(&mut self, bytes: &[u8], at: HostTime, out: &mut Vec<PaneSignal>) {
        if bytes.is_empty() {
            return;
        }
        self.screen.feed(bytes);
        self.dirty = true;
        let mut weak = false;
        // The last turn end, and the last report when it came after that.
        let mut end: Option<StatusState> = None;
        let mut last: Option<StatusState> = None;
        for signal in self.osc.feed(bytes) {
            match &signal {
                OscSignal::Notification(_) | OscSignal::Bell => {
                    weak = true;
                    continue;
                }
                OscSignal::Status(report) if report.app.as_deref() != Some(&*self.agent) => {
                    continue;
                }
                OscSignal::Status(_) => {}
            }
            // The stamp is a placeholder; the ones kept are stamped below.
            if let Some(Evidence::Osc7501(_, state)) = signal.evidence(Stamp { seq: 0, at }) {
                if matches!(state, StatusState::Done | StatusState::Error) {
                    end = Some(state);
                    last = None;
                } else {
                    last = Some(state);
                }
            }
        }
        for state in [end, last].into_iter().flatten() {
            out.push(PaneSignal::Evidence {
                evidence: Evidence::Osc7501(self.stamp(at), state),
                rule: None,
            });
        }
        if weak {
            out.push(PaneSignal::Evidence {
                evidence: Evidence::Weak(self.stamp(at)),
                rule: None,
            });
        }
    }

    /// O(rows * cols).
    pub fn resize(&mut self, size: TerminalSize) {
        self.screen.resize(size);
        self.dirty = true;
    }

    /// Output was lost before it got here. The screen starts over blank at
    /// `size`, knowing nothing of the real cursor and modes, and the rules
    /// stay quiet until [`Screen::in_sync`]: the program cleared its whole
    /// screen and set the cursor, origin mode, autowrap, insert mode and the
    /// scroll region, or sent RIS. A redraw before that could land text
    /// where the real screen does not show it and match a rule falsely.
    pub fn gap(&mut self, size: TerminalSize) {
        self.screen = Screen::after_loss(size);
        self.osc = OscScanner::new();
        self.reported = None;
        self.dirty = true;
    }

    /// The rules changed: evaluate again even with no new output.
    pub fn rules_changed(&mut self) {
        self.dirty = true;
    }

    /// The pane runs `agent` (its id), as the launch reconciliation learned
    /// it after the pane was attached: the OSC 7501 check names it from now
    /// on, and the next evaluation uses its rules. The screen, what was
    /// reported and the pane's place in the stream stay.
    pub fn set_agent(&mut self, agent: &str) {
        if &*self.agent != agent {
            self.agent = agent.into();
            self.dirty = true;
        }
    }

    /// When screen rules should next run: now for the first evaluation,
    /// then at most once per [`EVALUATE_EVERY`], and only after something
    /// changed. `None` when nothing did.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        if !self.dirty {
            return None;
        }
        Some(
            self.last_evaluated
                .map_or(now, |last| last + EVALUATE_EVERY),
        )
    }

    /// Runs `rules` (the set and whether it is an override) over the last
    /// rows and the title. Returns evidence when the outcome differs from
    /// the one last reported; a screen no rule matches, or an ambiguous
    /// one, returns nothing and forgets the last outcome. O(rows * cols) to
    /// read the rows plus [`RuleSet::evaluate`].
    pub fn evaluate(
        &mut self,
        now: Instant,
        at: HostTime,
        rules: Option<&(Arc<RuleSet>, bool)>,
    ) -> Option<PaneSignal> {
        self.dirty = false;
        self.last_evaluated = Some(now);
        if !self.screen.in_sync() {
            self.reported = None;
            return None;
        }
        let Some((set, overridden)) = rules else {
            self.reported = None;
            return None;
        };
        self.screen.tail(MAX_ROWS, &mut self.tail);
        let Verdict::Matched(rule) = set.evaluate(self.screen.title(), &self.tail) else {
            self.reported = None;
            return None;
        };
        let outcome = Outcome {
            rule: RuleRef {
                agent: set.agent().to_owned(),
                version: set.version(),
                rule: rule.name().to_owned(),
                overridden: *overridden,
            },
            report: rule.report(),
        };
        if self.reported.as_ref() == Some(&outcome) {
            return None;
        }
        self.reported = Some(outcome.clone());
        Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(self.stamp(at), outcome.report),
            rule: Some(outcome.rule),
        })
    }
}

#[cfg(test)]
mod tests;

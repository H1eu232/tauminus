// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Retry policy for a saved host link (ADR 0017).

const INITIAL_DELAY_MS: u64 = 500;
const MAX_DELAY_MS: u64 = 120_000;
const STABLE_UPTIME_MS: u64 = 60_000;
const AUTH_DELAYS_MS: [u64; 3] = [120_000, 300_000, 600_000];

/// Why a connection attempt failed or a live link was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Passing,
    Authentication,
    HostKey,
    UnsupportedPlatform,
    MissingPermission,
    SignInRequired,
}

/// Status and retry deadline on the same clock as the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    Reconnecting { attempt: u32, at_ms: u64 },
    NeedsAttention { at_ms: Option<u64> },
}

/// Computes the next retry for one host. The caller supplies elapsed
/// milliseconds from a monotonic clock and owns scheduling and cancellation.
#[derive(Debug)]
pub struct Ladder {
    up_since_ms: Option<u64>,
    passing_attempt: u32,
    passing_delay_ms: u64,
    auth_step: usize,
}

impl Default for Ladder {
    fn default() -> Self {
        Self {
            up_since_ms: None,
            passing_attempt: 0,
            passing_delay_ms: INITIAL_DELAY_MS,
            auth_step: 0,
        }
    }
}

impl Ladder {
    pub fn connected(&mut self, now_ms: u64) {
        self.up_since_ms = Some(now_ms);
    }

    /// Maps samples from 750 to 1250 across the permitted jitter interval.
    /// Near the cap the interval narrows to keep every retry within 120 s.
    pub fn failed(&mut self, now_ms: u64, failure: Failure, jitter_per_mille: u16) -> Retry {
        if self
            .up_since_ms
            .take()
            .is_some_and(|since_ms| now_ms.saturating_sub(since_ms) >= STABLE_UPTIME_MS)
        {
            *self = Self::default();
        }

        match failure {
            Failure::Passing => {
                let multiplier = u64::from(jitter_per_mille.clamp(750, 1_250));
                let earliest_ms = self.passing_delay_ms * 3 / 4;
                let latest_ms = (self.passing_delay_ms * 5 / 4).min(MAX_DELAY_MS);
                let delay_ms = earliest_ms + (latest_ms - earliest_ms) * (multiplier - 750) / 500;
                self.passing_attempt = self.passing_attempt.saturating_add(1);
                self.passing_delay_ms = (self.passing_delay_ms * 2).min(MAX_DELAY_MS);
                Retry::Reconnecting {
                    attempt: self.passing_attempt,
                    at_ms: now_ms.saturating_add(delay_ms),
                }
            }
            Failure::Authentication => {
                let delay_ms = AUTH_DELAYS_MS[self.auth_step];
                self.auth_step = (self.auth_step + 1).min(AUTH_DELAYS_MS.len() - 1);
                Retry::NeedsAttention {
                    at_ms: Some(now_ms.saturating_add(delay_ms)),
                }
            }
            Failure::HostKey
            | Failure::UnsupportedPlatform
            | Failure::MissingPermission
            | Failure::SignInRequired => Retry::NeedsAttention { at_ms: None },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Failure, Ladder, Retry};

    #[test]
    fn passing_faults_double_and_keep_retrying_at_the_cap() {
        let mut ladder = Ladder::default();
        let mut now_ms = 20_000;
        let delays = [
            500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 120_000,
        ];
        for attempt in 1..=30 {
            let step = usize::try_from(attempt - 1).unwrap().min(delays.len() - 1);
            let at_ms = now_ms + delays[step];
            let sample = if delays[step] == 120_000 {
                1_250
            } else {
                1_000
            };
            assert_eq!(
                ladder.failed(now_ms, Failure::Passing, sample),
                Retry::Reconnecting { attempt, at_ms },
            );
            now_ms = at_ms;
        }
    }

    #[test]
    fn passing_fault_jitter_is_bounded_by_a_quarter_and_the_cap() {
        for (sample, expected) in [
            (0, 375),
            (750, 375),
            (1_000, 500),
            (1_250, 625),
            (u16::MAX, 625),
        ] {
            let mut ladder = Ladder::default();
            assert_eq!(
                ladder.failed(0, Failure::Passing, sample),
                Retry::Reconnecting {
                    attempt: 1,
                    at_ms: expected,
                },
            );
        }

        for (sample, expected) in [(750, 90_000), (1_000, 105_000), (1_250, 120_000)] {
            let mut ladder = Ladder::default();
            let mut now_ms = 0;
            for _ in 0..8 {
                let Retry::Reconnecting { at_ms, .. } =
                    ladder.failed(now_ms, Failure::Passing, 1_000)
                else {
                    panic!("passing faults should schedule a retry");
                };
                now_ms = at_ms;
            }
            assert_eq!(
                ladder.failed(now_ms, Failure::Passing, sample),
                Retry::Reconnecting {
                    attempt: 9,
                    at_ms: now_ms + expected,
                },
            );
        }
    }

    #[test]
    fn only_a_stable_link_resets_the_ladder() {
        let mut ladder = Ladder::default();
        assert_eq!(
            ladder.failed(0, Failure::Passing, 1_000),
            Retry::Reconnecting {
                attempt: 1,
                at_ms: 500,
            },
        );
        ladder.connected(500);
        assert_eq!(
            ladder.failed(20_500, Failure::Passing, 1_000),
            Retry::Reconnecting {
                attempt: 2,
                at_ms: 21_500,
            },
        );
        ladder.connected(21_500);
        assert_eq!(
            ladder.failed(81_499, Failure::Passing, 1_000),
            Retry::Reconnecting {
                attempt: 3,
                at_ms: 83_499,
            },
        );
        ladder.connected(83_499);
        assert_eq!(
            ladder.failed(144_499, Failure::Passing, 1_000),
            Retry::Reconnecting {
                attempt: 1,
                at_ms: 144_999,
            },
        );
    }

    #[test]
    fn authentication_needs_attention_and_retries_slowly_until_a_stable_link() {
        let mut ladder = Ladder::default();
        let mut now_ms = 0;
        for delay_ms in [120_000, 300_000, 600_000, 600_000] {
            let at_ms = now_ms + delay_ms;
            assert_eq!(
                ladder.failed(now_ms, Failure::Authentication, 750),
                Retry::NeedsAttention { at_ms: Some(at_ms) },
            );
            now_ms = at_ms;
        }
        ladder.connected(now_ms);
        now_ms += 60_000;
        assert_eq!(
            ladder.failed(now_ms, Failure::Authentication, 1_250),
            Retry::NeedsAttention {
                at_ms: Some(now_ms + 120_000),
            },
        );
    }

    #[test]
    fn user_action_required_faults_have_no_retry_deadline() {
        for failure in [
            Failure::HostKey,
            Failure::UnsupportedPlatform,
            Failure::MissingPermission,
            Failure::SignInRequired,
        ] {
            let mut ladder = Ladder::default();
            assert!(matches!(
                ladder.failed(0, Failure::Passing, 1_000),
                Retry::Reconnecting { .. }
            ));
            assert_eq!(
                ladder.failed(100, failure, 1_000),
                Retry::NeedsAttention { at_ms: None },
            );
        }
    }
}

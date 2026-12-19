//! Idle-poll backoff. Raphael's core runs on a metered serverless plan, so an idle connector
//! polls slowly: the delay doubles from the base interval to a ceiling after each consecutive
//! empty poll and snaps back to the base the moment a job arrives.

use std::time::Duration;

pub const DEFAULT_POLL_INTERVAL_MS: u64 = 10_000;
pub const DEFAULT_POLL_MAX_INTERVAL_MS: u64 = 60_000;

/// Jitter shortens a delay by up to this fraction, so the ceiling is never exceeded and a
/// fleet of connectors that started together drifts apart.
const JITTER_FRACTION: f64 = 0.2;

#[derive(Debug, Clone)]
pub struct PollBackoff {
    base: Duration,
    max: Duration,
    empty_polls: u32,
}

impl PollBackoff {
    pub fn new(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max: max.max(base),
            empty_polls: 0,
        }
    }

    /// Delay (before jitter) after the `n`th consecutive empty poll, `n >= 1`:
    /// base, 2*base, 4*base, ... capped at max.
    pub fn nominal_delay(&self, n: u32) -> Duration {
        let factor = 1u32
            .checked_shl(n.saturating_sub(1).min(31))
            .unwrap_or(u32::MAX);
        self.base.saturating_mul(factor).min(self.max)
    }

    /// Apply jitter in `[0, 1)`: the result is within `[delay * 0.8, delay]`.
    pub fn jittered(delay: Duration, unit: f64) -> Duration {
        delay.mul_f64(1.0 - JITTER_FRACTION * unit.clamp(0.0, 1.0))
    }

    /// Record an empty poll and return how long to wait before the next one.
    pub fn next_idle_delay(&mut self) -> Duration {
        self.empty_polls = self.empty_polls.saturating_add(1);
        Self::jittered(self.nominal_delay(self.empty_polls), random_unit())
    }

    /// A job arrived: go back to the base interval.
    pub fn reset(&mut self) {
        self.empty_polls = 0;
    }

    pub fn consecutive_empty_polls(&self) -> u32 {
        self.empty_polls
    }
}

fn random_unit() -> f64 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    f64::from(n) / (f64::from(u32::MAX) + 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backoff() -> PollBackoff {
        PollBackoff::new(Duration::from_secs(10), Duration::from_secs(60))
    }

    #[test]
    fn nominal_schedule_doubles_then_caps() {
        let b = backoff();
        let secs: Vec<u64> = (1..=8).map(|n| b.nominal_delay(n).as_secs()).collect();
        assert_eq!(secs, vec![10, 20, 40, 60, 60, 60, 60, 60]);
    }

    #[test]
    fn huge_streaks_do_not_overflow() {
        let b = backoff();
        assert_eq!(b.nominal_delay(u32::MAX), Duration::from_secs(60));
    }

    #[test]
    fn jitter_stays_within_bounds() {
        let d = Duration::from_secs(60);
        assert_eq!(PollBackoff::jittered(d, 0.0), d);
        assert_eq!(PollBackoff::jittered(d, 1.0), Duration::from_secs(48));
        for _ in 0..1000 {
            let mut b = backoff();
            for _ in 0..6 {
                let delay = b.next_idle_delay();
                let nominal = b.nominal_delay(b.consecutive_empty_polls());
                assert!(delay <= nominal && delay >= nominal.mul_f64(0.8));
                assert!(delay <= Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn reset_returns_to_base_immediately() {
        let mut b = backoff();
        for _ in 0..5 {
            b.next_idle_delay();
        }
        assert_eq!(b.consecutive_empty_polls(), 5);
        b.reset();
        assert_eq!(b.consecutive_empty_polls(), 0);
        let first = b.next_idle_delay();
        assert!(first <= Duration::from_secs(10) && first >= Duration::from_secs(8));
    }

    #[test]
    fn max_below_base_is_clamped_to_base() {
        let b = PollBackoff::new(Duration::from_secs(10), Duration::from_secs(1));
        assert_eq!(b.nominal_delay(5), Duration::from_secs(10));
    }
}

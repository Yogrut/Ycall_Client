//! Reconnect policy shared by the control connection and the voice call.
//!
//! The defaults are the 6a values: 1 s → 2 s → 4 s → 5 s ... with ±20 %
//! jitter, a 60 s total budget, 5 s control pings with a 15 s silence timeout,
//! a 3 s "unstable" warning and a 12 s UDP no-downlink rebuild threshold.

/// Tunable reconnect thresholds. `enabled = false` keeps the old fail-fast
/// behavior (disconnect ends the call/control session immediately).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub enabled: bool,
    /// Delay before the first reconnect attempt (1-based attempt numbering).
    pub initial_delay_ms: u64,
    /// Exponential delay cap; the sequence is 1/2/4/5/5….
    pub max_delay_ms: u64,
    /// Total wall-clock budget from the first detected loss.
    pub total_timeout_ms: u64,
    /// Symmetric jitter percentage applied to each delay (0..=50).
    pub jitter_percent: u32,
    /// Control application-layer PING cadence.
    pub control_ping_ms: u64,
    /// Declare the control connection lost after this long without any server
    /// message (Pong/snapshot/result/...).
    pub control_timeout_ms: u64,
    /// Show `连接不稳（Ns 无下行）` from this no-downlink age, without
    /// entering reconnect.
    pub media_unstable_ms: u64,
    /// Rebuild the UDP/media session after this long without any valid
    /// authenticated downlink (RTT PONG or audio).
    pub media_timeout_ms: u64,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            initial_delay_ms: 1_000,
            max_delay_ms: 5_000,
            total_timeout_ms: 60_000,
            jitter_percent: 20,
            control_ping_ms: 5_000,
            control_timeout_ms: 15_000,
            media_unstable_ms: 3_000,
            media_timeout_ms: 12_000,
        }
    }
}

impl ReconnectPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.initial_delay_ms < 10 {
            return Err("reconnect.initial_delay_ms 需 >= 10".into());
        }
        if self.max_delay_ms < self.initial_delay_ms {
            return Err("reconnect.max_delay_ms 需 >= initial_delay_ms".into());
        }
        if self.total_timeout_ms < self.initial_delay_ms {
            return Err("reconnect.total_timeout_ms 需 >= initial_delay_ms".into());
        }
        if self.jitter_percent > 50 {
            return Err("reconnect.jitter_percent 需 <= 50".into());
        }
        if self.control_ping_ms < 10 {
            return Err("reconnect.control_ping_ms 需 >= 10".into());
        }
        if self.control_timeout_ms < self.control_ping_ms {
            return Err("reconnect.control_timeout_ms 需 >= control_ping_ms".into());
        }
        if self.media_unstable_ms < 10 {
            return Err("reconnect.media_unstable_ms 需 >= 10".into());
        }
        if self.media_timeout_ms < self.media_unstable_ms {
            return Err("reconnect.media_timeout_ms 需 >= media_unstable_ms".into());
        }
        Ok(())
    }

    /// Un-jittered delay for a 1-based reconnect attempt: 1 s, 2 s, 4 s, 5 s…
    pub fn base_delay_ms(&self, attempt: u32) -> u64 {
        let mut delay = self.initial_delay_ms;
        for _ in 1..attempt.max(1) {
            if delay >= self.max_delay_ms {
                break;
            }
            delay = delay.saturating_mul(2).min(self.max_delay_ms);
        }
        delay.min(self.max_delay_ms)
    }

    /// Jittered delay. `unit` is a deterministic value in `0.0..=1.0`; use
    /// [`Self::delay_ms`] for the real random delay.
    pub fn delay_ms_with_unit(&self, attempt: u32, unit: f64) -> u64 {
        let base = self.base_delay_ms(attempt) as f64;
        let unit = unit.clamp(0.0, 1.0);
        let percent = self.jitter_percent.min(100) as f64 / 100.0;
        let factor = 1.0 + (unit * 2.0 - 1.0) * percent;
        (base * factor).round().max(1.0) as u64
    }

    /// Randomised (±jitter) delay for a 1-based attempt.
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        self.delay_ms_with_unit(attempt, rand::random::<f64>())
    }
}

/// Progress shown by `Connection::Status` and `CallStats` while a reconnect is
/// in progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconnectStatus {
    /// 1-based attempt number currently being waited for or executed.
    pub attempt: u32,
    /// Milliseconds since the first detected loss.
    pub elapsed_ms: u64,
    /// Delay before the next attempt; 0 while an attempt is in flight.
    pub next_delay_ms: u64,
    /// Privacy-safe reason category/message from the first failure.
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_approved_6a_thresholds() {
        let p = ReconnectPolicy::default();
        assert!(p.enabled);
        assert_eq!(p.initial_delay_ms, 1_000);
        assert_eq!(p.max_delay_ms, 5_000);
        assert_eq!(p.total_timeout_ms, 60_000);
        assert_eq!(p.jitter_percent, 20);
        assert_eq!(p.control_ping_ms, 5_000);
        assert_eq!(p.control_timeout_ms, 15_000);
        assert_eq!(p.media_unstable_ms, 3_000);
        assert_eq!(p.media_timeout_ms, 12_000);
        p.validate().unwrap();
    }

    #[test]
    fn base_delay_is_one_two_four_then_five_second_cap() {
        let p = ReconnectPolicy::default();
        assert_eq!(
            (1..=8).map(|n| p.base_delay_ms(n)).collect::<Vec<_>>(),
            vec![1_000, 2_000, 4_000, 5_000, 5_000, 5_000, 5_000, 5_000]
        );
        assert_eq!(p.base_delay_ms(0), 1_000);
    }

    #[test]
    fn jitter_is_bounded_to_plus_or_minus_twenty_percent() {
        let p = ReconnectPolicy::default();
        assert_eq!(p.delay_ms_with_unit(1, 0.0), 800);
        assert_eq!(p.delay_ms_with_unit(1, 0.5), 1_000);
        assert_eq!(p.delay_ms_with_unit(1, 1.0), 1_200);
        assert_eq!(p.delay_ms_with_unit(3, 0.0), 3_200);
        assert_eq!(p.delay_ms_with_unit(3, 1.0), 4_800);
        assert_eq!(p.delay_ms_with_unit(4, 1.0), 6_000);
        assert_eq!(p.delay_ms_with_unit(4, 0.0), 4_000);
        for attempt in 1..=8 {
            let lo = p.delay_ms_with_unit(attempt, 0.0);
            let hi = p.delay_ms_with_unit(attempt, 1.0);
            assert!(lo >= 1 && lo <= hi);
        }
    }

    #[test]
    fn zero_jitter_is_exact_and_validation_rejects_bad_values() {
        let p = ReconnectPolicy {
            jitter_percent: 0,
            ..ReconnectPolicy::default()
        };
        assert_eq!(p.delay_ms_with_unit(2, 0.0), 2_000);
        assert_eq!(p.delay_ms_with_unit(2, 1.0), 2_000);

        let bad = ReconnectPolicy {
            initial_delay_ms: 0,
            ..ReconnectPolicy::default()
        };
        assert!(bad.validate().is_err());
        let bad = ReconnectPolicy {
            max_delay_ms: 500,
            ..ReconnectPolicy::default()
        };
        assert!(bad.validate().is_err());
        let bad = ReconnectPolicy {
            control_timeout_ms: 1_000,
            control_ping_ms: 5_000,
            ..ReconnectPolicy::default()
        };
        assert!(bad.validate().is_err());
        let bad = ReconnectPolicy {
            media_unstable_ms: 5_000,
            media_timeout_ms: 4_000,
            ..ReconnectPolicy::default()
        };
        assert!(bad.validate().is_err());
        let bad = ReconnectPolicy {
            jitter_percent: 51,
            ..ReconnectPolicy::default()
        };
        assert!(bad.validate().is_err());
    }
}

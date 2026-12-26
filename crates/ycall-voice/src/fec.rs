//! 7a FEC configuration and the fixed bitrate-budget guard.
//!
//! P1 added opt-in Opus in-band FEC with a fixed `packet_loss_perc` hint.
//! P6 makes the reviewed fixed-hint-20 configuration the default; `--no-fec`
//! / [`FecConfig`] with `enabled=false` restores the original 28 kbps path.
//! Feedback/adaptive loss (P3/P4/P5) was cancelled; no wire feedback is sent.

use std::time::{Duration, Instant};

pub const DEFAULT_FEC_ENABLED: bool = true;
/// P0 hint scan: hint20 beat hint10 across 5/10/15% loss; no-loss segSNR was
/// -0.003 dB vs FEC off32k (within the 0.3 dB gate) at +0.66 kbps.
pub const DEFAULT_FEC_FIXED_LOSS_PERC: u8 = 20;
/// Opus target when FEC is enabled. FEC/LBRR shares the same bitrate budget;
/// 32 kbps leaves room without assuming 28 kbps is free.
pub const DEFAULT_FEC_BITRATE_BPS: i32 = 32_000;
/// 1 s average payload ceiling for the FEC-on path.
pub const DEFAULT_FEC_MAX_AVG_BITRATE_BPS: u32 = 40_000;
pub const MAX_FEC_LOSS_PERC: u8 = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FecConfig {
    pub enabled: bool,
    /// Fixed `OPUS_SET_PACKET_LOSS_PERC` hint (1..=30 while enabled; default 20).
    pub fixed_loss_perc: u8,
    /// Target Opus bitrate when FEC is enabled (32 kbps default).
    pub bitrate_bps: i32,
    /// Soft ceiling on 1 s encoded-payload average before falling back to FEC off.
    pub max_avg_bitrate_bps: u32,
}

impl Default for FecConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_FEC_ENABLED,
            fixed_loss_perc: DEFAULT_FEC_FIXED_LOSS_PERC,
            bitrate_bps: DEFAULT_FEC_BITRATE_BPS,
            max_avg_bitrate_bps: DEFAULT_FEC_MAX_AVG_BITRATE_BPS,
        }
    }
}

impl FecConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.bitrate_bps < 6_000 || self.bitrate_bps > 510_000 {
            return Err(format!(
                "FEC 目标码率需在 6000..=510000 bps 之间（当前 {}）",
                self.bitrate_bps
            ));
        }
        if self.max_avg_bitrate_bps < self.bitrate_bps as u32 {
            return Err(format!(
                "FEC 平均码率上限 {} bps 不能低于目标码率 {} bps",
                self.max_avg_bitrate_bps, self.bitrate_bps
            ));
        }
        if self.fixed_loss_perc > MAX_FEC_LOSS_PERC {
            return Err(format!(
                "FEC packet_loss_perc 提示需在 0..={MAX_FEC_LOSS_PERC} 之间（当前 {}）",
                self.fixed_loss_perc
            ));
        }
        Ok(())
    }
}

/// Rolling 1 s encoded-payload budget. When a complete window exceeds the cap,
/// the caller revokes FEC for the rest of the call (to guarantee the ceiling).
#[derive(Debug)]
pub struct FecBudget {
    max_avg_bps: u32,
    window_start: Option<Instant>,
    window_bytes: u64,
    last_bps: u32,
    exceeded: bool,
}

impl FecBudget {
    pub fn new(max_avg_bps: u32) -> Self {
        Self {
            max_avg_bps,
            window_start: None,
            window_bytes: 0,
            last_bps: 0,
            exceeded: false,
        }
    }

    /// Record one encoded payload. `now` is explicit for deterministic tests.
    /// Returns true once the cap has been exceeded. `last_bps()` keeps updating
    /// on later windows so the same meter can feed the 1 s payload-kbps log.
    pub fn observe_at(&mut self, payload_bytes: usize, now: Instant) -> bool {
        let start = *self.window_start.get_or_insert(now);
        self.window_bytes = self.window_bytes.saturating_add(payload_bytes as u64);
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_secs(1) {
            let millis = elapsed.as_millis().max(1);
            let bps = ((u128::from(self.window_bytes) * 8 * 1000) / millis)
                .min(u128::from(u32::MAX)) as u32;
            self.last_bps = bps;
            self.window_bytes = 0;
            self.window_start = Some(now);
            if bps > self.max_avg_bps {
                self.exceeded = true;
            }
        }
        self.exceeded
    }

    pub fn last_bps(&self) -> u32 {
        self.last_bps
    }

    pub fn exceeded(&self) -> bool {
        self.exceeded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_on_with_reviewed_budget_values() {
        let config = FecConfig::default();
        assert!(config.enabled, "P6 default is on");
        assert_eq!(config.fixed_loss_perc, 20);
        assert_eq!(config.bitrate_bps, 32_000);
        assert_eq!(config.max_avg_bitrate_bps, 40_000);
        config.validate().unwrap();
        let off = FecConfig {
            enabled: false,
            ..FecConfig::default()
        };
        assert!(!off.enabled);
    }

    #[test]
    fn validation_rejects_bad_loss_rate_and_budget() {
        let bad = FecConfig {
            fixed_loss_perc: 31,
            ..FecConfig::default()
        };
        assert!(bad.validate().is_err());
        let bad = FecConfig {
            max_avg_bitrate_bps: 24_000,
            ..FecConfig::default()
        };
        assert!(bad.validate().is_err());
        let bad = FecConfig {
            bitrate_bps: 5_000,
            ..FecConfig::default()
        };
        assert!(bad.validate().is_err());
        let ok = FecConfig {
            fixed_loss_perc: 30,
            ..FecConfig::default()
        };
        ok.validate().unwrap();
    }

    #[test]
    fn budget_trips_after_a_full_over_cap_window() {
        let base = Instant::now();
        let mut budget = FecBudget::new(40_000);
        // 80 bytes / 20 ms = 32 kbps, under the cap.
        for i in 0..50u64 {
            assert!(!budget.observe_at(80, base + Duration::from_millis(i * 20)));
        }
        assert!(!budget.observe_at(0, base + Duration::from_secs(1)));
        assert_eq!(budget.last_bps(), 32_000);
        assert!(!budget.exceeded());
        // 140 bytes / 20 ms = 56 kbps => next full window trips.
        for i in 0..50u64 {
            let at = base + Duration::from_secs(1) + Duration::from_millis(i * 20);
            let _ = budget.observe_at(140, at);
        }
        let _ = budget.observe_at(0, base + Duration::from_secs(2));
        assert!(budget.exceeded());
        assert!(budget.last_bps() > 40_000);
        assert!(budget.observe_at(0, base + Duration::from_secs(3)));
    }

    #[test]
    fn budget_ignores_partial_windows() {
        let base = Instant::now();
        let mut budget = FecBudget::new(40_000);
        for _ in 0..20 {
            assert!(!budget.observe_at(300, base));
        }
        assert!(!budget.exceeded(), "partial window is not judged");
    }
}

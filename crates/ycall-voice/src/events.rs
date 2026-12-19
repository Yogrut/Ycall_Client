//! Pure jitter-buffer event detection and text formatting for the call log.
//!
//! The supervisor feeds one snapshot sample every ~50 ms. This module decides
//! when to emit a `jitter-high` (single-speaker buffered packets >= 15) or
//! `jitter-burst` (late + overflow increments >= 3 within a 1 s window) event
//! and formats it with a UTC timestamp. No I/O and no clock access here: every
//! time value is injected, so the detector is deterministic in unit tests.

use crate::wallclock::format_unix_ms_utc;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(crate) const JITTER_HIGH_PACKETS: usize = 15;
pub(crate) const JITTER_BURST_PACKETS: u64 = 3;
pub(crate) const JITTER_BURST_WINDOW: Duration = Duration::from_secs(1);
pub(crate) const JITTER_BURST_QUIET: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub(crate) struct JitterEventConfig {
    pub high_packets: usize,
    pub burst_packets: u64,
    pub burst_window: Duration,
    pub burst_quiet: Duration,
}

impl Default for JitterEventConfig {
    fn default() -> Self {
        Self {
            high_packets: JITTER_HIGH_PACKETS,
            burst_packets: JITTER_BURST_PACKETS,
            burst_window: JITTER_BURST_WINDOW,
            burst_quiet: JITTER_BURST_QUIET,
        }
    }
}

/// One supervisor sample. `buffered` is the maximum buffered packet count
/// over a single speaker (the per-speaker snapshot value); if a backend ever
/// lacks per-speaker data the caller falls back to the sum and leaves a TODO.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JitterSample {
    pub now: Instant,
    pub wall_unix_ms: u64,
    pub live_elapsed_ms: u64,
    pub buffered: usize,
    pub late: u64,
    pub overflow: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JitterEventKind {
    HighWater,
    Burst,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JitterEvent {
    pub kind: JitterEventKind,
    pub start_wall_unix_ms: u64,
    pub start_live_elapsed_ms: u64,
    pub duration_ms: u64,
    pub peak_packets: usize,
    pub late_delta: u64,
    pub overflow_delta: u64,
    /// High-water threshold for `HighWater`, burst packet threshold for `Burst`.
    pub threshold: u64,
    /// Burst sliding-window length in ms (0 for `HighWater`).
    pub window_ms: u64,
}

struct HighEpisode {
    start: Instant,
    start_wall_unix_ms: u64,
    start_live_elapsed_ms: u64,
    peak: usize,
    late_start: u64,
    overflow_start: u64,
}

struct BurstEpisode {
    start: Instant,
    start_wall_unix_ms: u64,
    start_live_elapsed_ms: u64,
    last_increment: Instant,
    last_increment_wall_unix_ms: u64,
    late_delta: u64,
    overflow_delta: u64,
    peak: usize,
}

pub(crate) struct JitterEventDetector {
    config: JitterEventConfig,
    high: Option<HighEpisode>,
    prev_late: u64,
    prev_overflow: u64,
    last_late: u64,
    last_overflow: u64,
    /// `(arrival time of increment, late delta, overflow delta)` within the
    /// sliding window; only used while no burst episode is active.
    window: VecDeque<(Instant, u64, u64)>,
    burst: Option<BurstEpisode>,
}

impl JitterEventDetector {
    pub(crate) fn new(config: JitterEventConfig) -> Self {
        Self {
            config,
            high: None,
            prev_late: 0,
            prev_overflow: 0,
            last_late: 0,
            last_overflow: 0,
            window: VecDeque::new(),
            burst: None,
        }
    }

    pub(crate) fn observe(&mut self, sample: &JitterSample) -> Vec<JitterEvent> {
        let mut events = Vec::new();
        self.last_late = sample.late;
        self.last_overflow = sample.overflow;

        // --- high-water episode: buffered >= 15 (per-speaker max) ----------
        if sample.buffered >= self.config.high_packets {
            match &mut self.high {
                Some(episode) => episode.peak = episode.peak.max(sample.buffered),
                None => {
                    self.high = Some(HighEpisode {
                        start: sample.now,
                        start_wall_unix_ms: sample.wall_unix_ms,
                        start_live_elapsed_ms: sample.live_elapsed_ms,
                        peak: sample.buffered,
                        late_start: sample.late,
                        overflow_start: sample.overflow,
                    });
                }
            }
        } else if let Some(episode) = self.high.take() {
            events.push(JitterEvent {
                kind: JitterEventKind::HighWater,
                start_wall_unix_ms: episode.start_wall_unix_ms,
                start_live_elapsed_ms: episode.start_live_elapsed_ms,
                duration_ms: sample
                    .now
                    .saturating_duration_since(episode.start)
                    .as_millis() as u64,
                peak_packets: episode.peak,
                late_delta: sample.late.saturating_sub(episode.late_start),
                overflow_delta: sample.overflow.saturating_sub(episode.overflow_start),
                threshold: self.config.high_packets as u64,
                window_ms: 0,
            });
        }

        // --- late/overflow burst: >= 3 increments within 1 s ----------------
        let delta_late = sample.late.saturating_sub(self.prev_late);
        let delta_overflow = sample.overflow.saturating_sub(self.prev_overflow);
        self.prev_late = self.prev_late.max(sample.late);
        self.prev_overflow = self.prev_overflow.max(sample.overflow);
        let delta = delta_late.saturating_add(delta_overflow);

        // Close an active episode first once a full quiet gap has elapsed, so
        // a later increment starts a fresh episode instead of extending it.
        if let Some(episode) = &self.burst
            && sample.now.saturating_duration_since(episode.last_increment)
                >= self.config.burst_quiet
        {
            let episode = self.burst.take().expect("checked above");
            events.push(self.burst_event(&episode));
        }

        // Slide the window while no episode is active.
        while let Some((at, _, _)) = self.window.front() {
            if sample.now.saturating_duration_since(*at) > self.config.burst_window {
                self.window.pop_front();
            } else {
                break;
            }
        }

        if let Some(episode) = &mut self.burst {
            episode.peak = episode.peak.max(sample.buffered);
            if delta > 0 {
                episode.late_delta = episode.late_delta.saturating_add(delta_late);
                episode.overflow_delta = episode.overflow_delta.saturating_add(delta_overflow);
                episode.last_increment = sample.now;
                episode.last_increment_wall_unix_ms = sample.wall_unix_ms;
            }
        } else {
            if delta > 0 {
                self.window
                    .push_back((sample.now, delta_late, delta_overflow));
            }
            let window_late: u64 = self.window.iter().map(|(_, late, _)| *late).sum();
            let window_overflow: u64 = self.window.iter().map(|(_, _, overflow)| *overflow).sum();
            if window_late.saturating_add(window_overflow) >= self.config.burst_packets {
                let (start, _, _) = *self.window.front().expect("window is non-empty");
                let elapsed_ms = sample.now.saturating_duration_since(start).as_millis() as u64;
                let episode = BurstEpisode {
                    start,
                    start_wall_unix_ms: sample.wall_unix_ms.saturating_sub(elapsed_ms),
                    start_live_elapsed_ms: sample.live_elapsed_ms.saturating_sub(elapsed_ms),
                    last_increment: sample.now,
                    last_increment_wall_unix_ms: sample.wall_unix_ms,
                    late_delta: window_late,
                    overflow_delta: window_overflow,
                    peak: sample.buffered,
                };
                self.window.clear();
                self.burst = Some(episode);
            }
        }

        events
    }

    /// Flush episodes still open when the call ends. Counters are the last
    /// observed cumulative ones. High-water duration runs until `now`; burst
    /// duration runs from the first to the last increment.
    pub(crate) fn finish(
        &mut self,
        now: Instant,
        wall_unix_ms: u64,
        live_elapsed_ms: u64,
    ) -> Vec<JitterEvent> {
        let mut events = Vec::new();
        if let Some(episode) = self.high.take() {
            events.push(JitterEvent {
                kind: JitterEventKind::HighWater,
                start_wall_unix_ms: episode.start_wall_unix_ms,
                start_live_elapsed_ms: episode.start_live_elapsed_ms,
                duration_ms: now.saturating_duration_since(episode.start).as_millis() as u64,
                peak_packets: episode.peak,
                late_delta: self.last_late.saturating_sub(episode.late_start),
                overflow_delta: self.last_overflow.saturating_sub(episode.overflow_start),
                threshold: self.config.high_packets as u64,
                window_ms: 0,
            });
        }
        if let Some(episode) = self.burst.take() {
            let mut event = self.burst_event(&episode);
            event.start_wall_unix_ms = event.start_wall_unix_ms.min(wall_unix_ms);
            event.start_live_elapsed_ms = event.start_live_elapsed_ms.min(live_elapsed_ms);
            events.push(event);
        }
        events
    }

    fn burst_event(&self, episode: &BurstEpisode) -> JitterEvent {
        JitterEvent {
            kind: JitterEventKind::Burst,
            start_wall_unix_ms: episode.start_wall_unix_ms,
            start_live_elapsed_ms: episode.start_live_elapsed_ms,
            duration_ms: episode
                .last_increment
                .saturating_duration_since(episode.start)
                .as_millis() as u64,
            peak_packets: episode.peak,
            late_delta: episode.late_delta,
            overflow_delta: episode.overflow_delta,
            threshold: self.config.burst_packets,
            window_ms: self.config.burst_window.as_millis() as u64,
        }
    }
}

/// One event log line: UTC start timestamp, peak packets, duration, late /
/// overflow totals and the most recent RTT sample (or an em dash).
pub(crate) fn format_jitter_event(event: &JitterEvent, rtt_last_ms: Option<f64>) -> String {
    let stamp = format_unix_ms_utc(event.start_wall_unix_ms);
    let live = event.start_live_elapsed_ms as f64 / 1000.0;
    let rtt = match rtt_last_ms {
        Some(ms) => format!("{ms:.1} ms"),
        None => "—".to_string(),
    };
    match event.kind {
        JitterEventKind::HighWater => format!(
            "[{stamp}] jitter-high: 峰值 {} 包（单 speaker 最大；≥{}），持续 {} ms；期间 late +{} / overflow +{}；最近 RTT {rtt}（Live+{live:.1}s）",
            event.peak_packets,
            event.threshold,
            event.duration_ms,
            event.late_delta,
            event.overflow_delta,
        ),
        JitterEventKind::Burst => format!(
            "[{stamp}] jitter-burst: {:.1} s 内 late +{} / overflow +{}（≥{}），峰值 {} 包（单 speaker 最大），持续 {} ms；最近 RTT {rtt}（Live+{live:.1}s）",
            event.window_ms as f64 / 1000.0,
            event.late_delta,
            event.overflow_delta,
            event.threshold,
            event.peak_packets,
            event.duration_ms,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_WALL_MS: u64 = 1_700_000_000_000;

    fn sample(
        now: Instant,
        t0: Instant,
        buffered: usize,
        late: u64,
        overflow: u64,
    ) -> JitterSample {
        let elapsed_ms = now.saturating_duration_since(t0).as_millis() as u64;
        JitterSample {
            now,
            wall_unix_ms: BASE_WALL_MS + elapsed_ms,
            live_elapsed_ms: 10_000 + elapsed_ms,
            buffered,
            late,
            overflow,
        }
    }

    fn detector() -> (JitterEventDetector, Instant) {
        let t0 = Instant::now();
        (JitterEventDetector::new(JitterEventConfig::default()), t0)
    }

    #[test]
    fn high_water_starts_at_15_records_peak_and_closes_below_15() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(d.observe(&sample(ms(0), t0, 5, 10, 0)).is_empty());
        assert!(d.observe(&sample(ms(100), t0, 16, 10, 0)).is_empty());
        assert!(d.observe(&sample(ms(150), t0, 20, 12, 0)).is_empty());
        assert!(d.observe(&sample(ms(200), t0, 18, 13, 1)).is_empty());
        // Still >= 15: 15 is inclusive, episode stays open.
        assert!(d.observe(&sample(ms(250), t0, 15, 13, 1)).is_empty());
        let events = d.observe(&sample(ms(300), t0, 14, 15, 2));
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.kind, JitterEventKind::HighWater);
        assert_eq!(event.peak_packets, 20);
        assert_eq!(event.duration_ms, 200);
        assert_eq!(event.start_wall_unix_ms, BASE_WALL_MS + 100);
        assert_eq!(event.start_live_elapsed_ms, 10_100);
        assert_eq!(event.late_delta, 5);
        assert_eq!(event.overflow_delta, 2);
        assert_eq!(event.threshold, 15);
        // Exactly one event per episode.
        assert!(d.observe(&sample(ms(350), t0, 10, 15, 2)).is_empty());
    }

    #[test]
    fn high_water_never_reached_and_finish_flush() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(d.observe(&sample(ms(0), t0, 14, 0, 0)).is_empty());
        assert!(d.finish(ms(100), BASE_WALL_MS + 100, 10_100).is_empty());

        assert!(d.observe(&sample(ms(200), t0, 15, 0, 0)).is_empty());
        let events = d.finish(ms(500), BASE_WALL_MS + 500, 10_500);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration_ms, 300);
        assert_eq!(events[0].peak_packets, 15);
    }

    #[test]
    fn burst_triggers_on_three_increments_within_one_second() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(d.observe(&sample(ms(0), t0, 3, 0, 0)).is_empty());
        assert!(d.observe(&sample(ms(100), t0, 4, 1, 0)).is_empty());
        assert!(d.observe(&sample(ms(250), t0, 5, 2, 0)).is_empty());
        // Third increment at 400 ms -> window sum 3 -> episode starts at 100 ms.
        assert!(d.observe(&sample(ms(400), t0, 9, 3, 0)).is_empty());
        // Still incrementing: episode is extended, peak updated.
        assert!(d.observe(&sample(ms(500), t0, 12, 3, 1)).is_empty());
        // Quiet gap of 1 s from the last increment closes it.
        let events = d.observe(&sample(ms(1500), t0, 6, 3, 1));
        assert_eq!(events.len(), 1, "events: {events:?}");
        let event = &events[0];
        assert_eq!(event.kind, JitterEventKind::Burst);
        assert_eq!(event.start_wall_unix_ms, BASE_WALL_MS + 100);
        assert_eq!(event.start_live_elapsed_ms, 10_100);
        assert_eq!(event.duration_ms, 400);
        assert_eq!(event.late_delta, 3);
        assert_eq!(event.overflow_delta, 1);
        assert_eq!(event.peak_packets, 12);
        assert_eq!(event.threshold, 3);
        assert_eq!(event.window_ms, 1000);
    }

    #[test]
    fn burst_ignores_spread_out_single_increments_and_overlapping_episodes() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        // One increment every 600 ms: never 3 inside any 1 s window.
        for (i, at) in [0u64, 600, 1200, 1800, 2400].iter().enumerate() {
            let events = d.observe(&sample(ms(*at), t0, 2, i as u64, 0));
            assert!(events.is_empty(), "unexpected event at {at}: {events:?}");
        }
        // After a >1 s gap the window is empty. Two increments (late +1 at
        // 4100, overflow +1 at 4200) are only 2 in the window -> no event.
        assert!(d.observe(&sample(ms(4000), t0, 2, 4, 0)).is_empty());
        assert!(d.observe(&sample(ms(4100), t0, 2, 5, 0)).is_empty());
        assert!(d.observe(&sample(ms(4200), t0, 2, 5, 1)).is_empty());
        assert!(d.observe(&sample(ms(5300), t0, 2, 5, 1)).is_empty());
        // A burst starts at 6000 (late +1, then late +2 = 3 in 1 s), continues
        // at 6400 (late +2), then closes after 1 s of quiet at 7400.
        assert!(d.observe(&sample(ms(6000), t0, 2, 6, 1)).is_empty());
        assert!(d.observe(&sample(ms(6200), t0, 2, 8, 1)).is_empty());
        assert!(d.observe(&sample(ms(6400), t0, 2, 10, 1)).is_empty());
        let events = d.observe(&sample(ms(7400), t0, 2, 10, 1));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].late_delta, 5);
        assert_eq!(events[0].overflow_delta, 0);
        assert_eq!(events[0].duration_ms, 400);
        assert_eq!(events[0].start_wall_unix_ms, BASE_WALL_MS + 6000);
        // A fresh single increment after the close must not extend the old
        // episode and cannot start a new burst by itself.
        assert!(d.observe(&sample(ms(9000), t0, 2, 11, 1)).is_empty());
    }

    #[test]
    fn burst_finish_flushes_an_active_episode() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        for (at, late) in [(0, 0), (100, 1), (200, 2), (300, 3)] {
            assert!(d.observe(&sample(ms(at), t0, 4, late, 0)).is_empty());
        }
        let events = d.finish(ms(350), BASE_WALL_MS + 350, 10_350);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].late_delta, 3);
        assert_eq!(events[0].duration_ms, 200);
    }

    #[test]
    fn high_water_and_burst_events_are_independent() {
        let (mut d, t0) = detector();
        let ms = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(d.observe(&sample(ms(0), t0, 16, 0, 0)).is_empty());
        assert!(d.observe(&sample(ms(100), t0, 16, 1, 0)).is_empty());
        assert!(d.observe(&sample(ms(200), t0, 16, 2, 0)).is_empty());
        assert!(d.observe(&sample(ms(300), t0, 16, 3, 0)).is_empty());
        let events = d.observe(&sample(ms(400), t0, 10, 3, 0));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, JitterEventKind::HighWater);
        // The burst episode is still active (no quiet gap yet); flush emits it.
        let events = d.finish(ms(500), BASE_WALL_MS + 500, 10_500);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, JitterEventKind::Burst);
        assert_eq!(events[0].late_delta, 3);
    }

    #[test]
    fn jitter_event_lines_carry_utc_rtt_peak_and_duration() {
        let event = JitterEvent {
            kind: JitterEventKind::HighWater,
            start_wall_unix_ms: 1_700_000_001_234,
            start_live_elapsed_ms: 42_300,
            duration_ms: 340,
            peak_packets: 18,
            late_delta: 0,
            overflow_delta: 0,
            threshold: 15,
            window_ms: 0,
        };
        let line = format_jitter_event(&event, Some(3.0));
        assert!(line.starts_with("[2023-11-14T22:13:21.234Z] jitter-high:"));
        assert!(line.contains("峰值 18 包"));
        assert!(line.contains("≥15"));
        assert!(line.contains("持续 340 ms"));
        assert!(line.contains("最近 RTT 3.0 ms"));
        assert!(line.contains("Live+42.3s"));
        let no_rtt = format_jitter_event(&event, None);
        assert!(no_rtt.contains("最近 RTT —"));

        let burst = JitterEvent {
            kind: JitterEventKind::Burst,
            start_wall_unix_ms: 1_700_000_001_234,
            start_live_elapsed_ms: 10_000,
            duration_ms: 480,
            peak_packets: 12,
            late_delta: 4,
            overflow_delta: 2,
            threshold: 3,
            window_ms: 1000,
        };
        let line = format_jitter_event(&burst, Some(12.34));
        assert!(line.contains("jitter-burst: 1.0 s 内 late +4 / overflow +2（≥3）"));
        assert!(line.contains("峰值 12 包"));
        assert!(line.contains("持续 480 ms"));
        assert!(line.contains("最近 RTT 12.3 ms"));
    }
}

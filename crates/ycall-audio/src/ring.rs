//! Lock-free audio queues.
//!
//! Both are built on `crossbeam_queue::ArrayQueue`, which is a bounded
//! lock-free MPMC queue: no mutex, no allocation after construction.
//!
//! HARD RULE for every audio callback: no allocation, no locking, no decoding,
//! no network I/O. Only preallocated buffers, atomics and these queue calls.

use crate::FRAME_SAMPLES;
use crossbeam_queue::ArrayQueue;
use std::sync::atomic::{AtomicU64, Ordering};

/// 48 kHz mono capture frames waiting for the encoder thread.
///
/// Capacity is in frames (default 10). When full, the oldest frame is dropped
/// and counted; the audio callback never blocks.
pub struct CaptureQueue {
    queue: ArrayQueue<[i16; FRAME_SAMPLES]>,
    pushed_frames: AtomicU64,
    dropped_frames: AtomicU64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureQueueStats {
    pub pushed_frames: u64,
    pub dropped_frames: u64,
    pub queued_frames: usize,
}

impl CaptureQueue {
    pub fn new(capacity_frames: usize) -> Self {
        Self {
            queue: ArrayQueue::new(capacity_frames.max(1)),
            pushed_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        self.queue.capacity()
    }

    /// Called from the capture audio callback. Never blocks.
    pub fn push_frame(&self, frame: [i16; FRAME_SAMPLES]) {
        self.pushed_frames.fetch_add(1, Ordering::Relaxed);
        // force_push replaces the oldest element when full and returns it.
        if self.queue.force_push(frame).is_some() {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Called from the encoder thread.
    pub fn pop_frame(&self) -> Option<[i16; FRAME_SAMPLES]> {
        self.queue.pop()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn stats(&self) -> CaptureQueueStats {
        CaptureQueueStats {
            pushed_frames: self.pushed_frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            queued_frames: self.queue.len(),
        }
    }
}

/// Samples of 48 kHz mono i16 queued for playback (one frame = 960 samples).
///
/// Producer: the playback ticker / echo worker. Consumer: output callback.
/// The playback callback pops samples; when empty it fills zeros and records
/// one underrun event per callback (see `note_underrun`).
pub struct PlaybackRing {
    queue: ArrayQueue<i16>,
    capacity_samples: usize,
    written_frames: AtomicU64,
    overflow_frames: AtomicU64,
    underruns: AtomicU64,
    level_samples: AtomicU64,
    level_min_samples: AtomicU64,
    level_max_samples: AtomicU64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackRingStats {
    pub written_frames: u64,
    pub overflow_frames: u64,
    pub underruns: u64,
    pub level_frames: f32,
    pub level_min_frames: f32,
    pub level_max_frames: f32,
}

impl PlaybackRing {
    /// `capacity_frames` is in 20 ms frames (default 6 = 120 ms).
    pub fn new(capacity_frames: usize) -> Self {
        let capacity_samples = capacity_frames.max(1) * FRAME_SAMPLES;
        Self {
            queue: ArrayQueue::new(capacity_samples),
            capacity_samples,
            written_frames: AtomicU64::new(0),
            overflow_frames: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            level_samples: AtomicU64::new(0),
            level_min_samples: AtomicU64::new(u64::MAX),
            level_max_samples: AtomicU64::new(0),
        }
    }

    pub fn capacity_samples(&self) -> usize {
        self.capacity_samples
    }

    /// Prefill with silence at startup so playback starts on a non-zero water
    /// level (target 2-3 frames).
    pub fn prefill_silence(&self, frames: usize) {
        let samples = (frames * FRAME_SAMPLES).min(self.capacity_samples);
        for _ in 0..samples {
            let _ = self.queue.push(0);
        }
        self.record_level();
    }

    /// Push one 48 kHz mono frame from a non-callback producer thread.
    /// If there is not enough room the *new* frame is dropped and counted.
    pub fn write_frame(&self, frame: &[i16; FRAME_SAMPLES]) -> bool {
        if self.queue.len() + FRAME_SAMPLES > self.capacity_samples {
            self.overflow_frames.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        for &sample in frame {
            // Capacity was checked above; only the producer writes here.
            let _ = self.queue.push(sample);
        }
        self.written_frames.fetch_add(1, Ordering::Relaxed);
        self.record_level();
        true
    }

    /// Called from the output audio callback. Returns None when the ring is
    /// empty (the callback then writes zeros for the rest of its buffer).
    pub fn pop_sample(&self) -> Option<i16> {
        self.queue.pop()
    }

    /// Convenience for tests / callers that want a slice read.
    pub fn read_into(&self, out: &mut [i16]) -> usize {
        let mut count = 0;
        while count < out.len() {
            match self.pop_sample() {
                Some(sample) => {
                    out[count] = sample;
                    count += 1;
                }
                None => break,
            }
        }
        count
    }

    pub fn len_samples(&self) -> usize {
        self.queue.len()
    }

    pub fn level_frames(&self) -> f32 {
        self.queue.len() as f32 / FRAME_SAMPLES as f32
    }

    /// Record the current level into the min/max statistics. Called by the
    /// ticker after each write, at prefill, and by the output callback after
    /// it has drained its buffer.
    pub fn record_level(&self) {
        let level = self.queue.len() as u64;
        self.level_samples.store(level, Ordering::Relaxed);
        self.level_min_samples.fetch_min(level, Ordering::Relaxed);
        self.level_max_samples.fetch_max(level, Ordering::Relaxed);
    }

    /// One underrun event per output callback that ran short of samples.
    pub fn note_underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> PlaybackRingStats {
        let min = self.level_min_samples.load(Ordering::Relaxed);
        let max = self.level_max_samples.load(Ordering::Relaxed);
        // The output callback drains samples between producer writes, so a
        // recorded min can lag the live level. Fold the live level into the
        // returned range so every snapshot satisfies
        // level_min_frames <= level_frames <= level_max_frames.
        let live = self.queue.len() as u64;
        let min = if min == u64::MAX { live } else { min.min(live) };
        let max = max.max(live);
        PlaybackRingStats {
            written_frames: self.written_frames.load(Ordering::Relaxed),
            overflow_frames: self.overflow_frames.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            level_frames: live as f32 / FRAME_SAMPLES as f32,
            level_min_frames: min as f32 / FRAME_SAMPLES as f32,
            level_max_frames: max as f32 / FRAME_SAMPLES as f32,
        }
    }
}

impl Default for PlaybackRing {
    fn default() -> Self {
        Self::new(6)
    }
}

/// How many frames one ticker wake may produce for the current ring level.
///
/// The ticker is water-level driven, not a wall-clock 20 ms metronome: it
/// wakes often (default every 5 ms) and only calls `tick()` while the level
/// is below `target_frames`. This keeps the Mixer cadence locked to the output
/// device clock and avoids the slow drift of an independent system timer
/// (which fills the ring or drains it, causing periodic drops / underruns).
/// 0 means "do not call tick() on this wake".
pub fn ticker_pull_budget(level_samples: usize, target_frames: usize) -> usize {
    let target_samples = target_frames * FRAME_SAMPLES;
    if level_samples >= target_samples {
        0
    } else {
        (target_samples - level_samples).div_ceil(FRAME_SAMPLES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked_frame(marker: i16) -> [i16; FRAME_SAMPLES] {
        let mut frame = [0i16; FRAME_SAMPLES];
        frame[0] = marker;
        frame[FRAME_SAMPLES - 1] = marker;
        frame
    }

    #[test]
    fn capture_queue_is_fifo_and_drops_the_oldest_when_full() {
        let queue = CaptureQueue::new(10);
        for i in 0..12i16 {
            queue.push_frame(marked_frame(i));
        }
        assert_eq!(queue.len(), 10);
        let stats = queue.stats();
        assert_eq!(stats.pushed_frames, 12);
        assert_eq!(stats.dropped_frames, 2);
        // Frames 0 and 1 were dropped; the newest 10 remain in order.
        for expected in 2..12i16 {
            let frame = queue.pop_frame().expect("frame should be queued");
            assert_eq!(frame[0], expected);
            assert_eq!(frame[FRAME_SAMPLES - 1], expected);
        }
        assert!(queue.pop_frame().is_none());
        assert!(queue.is_empty());
    }

    #[test]
    fn capture_queue_keeps_order_for_small_counts() {
        let queue = CaptureQueue::new(3);
        queue.push_frame(marked_frame(7));
        queue.push_frame(marked_frame(8));
        assert_eq!(queue.pop_frame().unwrap()[0], 7);
        queue.push_frame(marked_frame(9));
        assert_eq!(queue.pop_frame().unwrap()[0], 8);
        assert_eq!(queue.pop_frame().unwrap()[0], 9);
        assert_eq!(queue.stats().dropped_frames, 0);
    }

    #[test]
    fn playback_ring_prefills_target_level_and_counts_overflow() {
        let ring = PlaybackRing::new(6);
        ring.prefill_silence(3);
        assert_eq!(ring.len_samples(), 3 * FRAME_SAMPLES);
        assert_eq!(ring.level_frames(), 3.0);
        assert_eq!(ring.stats().level_min_frames, 3.0);
        assert_eq!(ring.stats().level_max_frames, 3.0);

        let mut frame = [0i16; FRAME_SAMPLES];
        frame[0] = 42;
        assert!(ring.write_frame(&frame));
        assert_eq!(ring.level_frames(), 4.0);
        assert!(ring.write_frame(&frame));
        assert!(ring.write_frame(&frame)); // level 6 = full
        assert_eq!(ring.level_frames(), 6.0);
        assert!(!ring.write_frame(&frame)); // full: new frame dropped
        let stats = ring.stats();
        assert_eq!(stats.overflow_frames, 1);
        assert_eq!(stats.written_frames, 3);
        assert_eq!(stats.level_max_frames, 6.0);
    }

    #[test]
    fn playback_ring_preserves_sample_order_across_wrap() {
        let ring = PlaybackRing::new(2); // capacity 1920 samples
        let mut first = [0i16; FRAME_SAMPLES];
        let mut second = [0i16; FRAME_SAMPLES];
        for i in 0..FRAME_SAMPLES {
            first[i] = (i % 300) as i16;
            second[i] = 1000 + (i % 300) as i16;
        }
        assert!(ring.write_frame(&first));
        assert!(ring.write_frame(&second)); // ring full
        let mut part = vec![0i16; 500];
        assert_eq!(ring.read_into(&mut part), 500);
        assert_eq!(part[0], 0);
        assert_eq!(part[499], 499 % 300);
        // Pop another 1000 to make room, then write a wrapped frame.
        let mut drain = vec![0i16; 1000];
        assert_eq!(ring.read_into(&mut drain), 1000);
        let mut third = [7i16; FRAME_SAMPLES];
        third[FRAME_SAMPLES - 1] = 8;
        assert!(ring.write_frame(&third));
        let mut rest = Vec::new();
        let mut chunk = [0i16; 300];
        loop {
            let n = ring.read_into(&mut chunk);
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&chunk[..n]);
        }
        // 1920 old samples were queued; 500 + 1000 were read, so 420 old
        // samples remain before the new 960-sample wrapped frame.
        assert_eq!(rest.len(), 2 * FRAME_SAMPLES - 1500 + FRAME_SAMPLES);
        assert_eq!(rest[0], 1000 + (540 % 300) as i16);
        assert_eq!(rest[rest.len() - 1], 8);
        assert_eq!(ring.len_samples(), 0);
    }

    #[test]
    fn playback_ring_empty_read_returns_zero_and_underrun_is_counted_separately() {
        let ring = PlaybackRing::new(3);
        let mut out = [0i16; 480];
        assert_eq!(ring.read_into(&mut out), 0);
        ring.note_underrun();
        assert_eq!(ring.stats().underruns, 1);
    }

    #[test]
    fn ticker_pull_budget_only_refills_below_target_and_never_chases_a_clock() {
        // 3 frames target = 2880 samples.
        assert_eq!(ticker_pull_budget(0, 3), 3);
        assert_eq!(ticker_pull_budget(960, 3), 2);
        assert_eq!(ticker_pull_budget(2 * 960, 3), 1);
        // Fractional levels are counted in samples: any deficit produces one frame.
        assert_eq!(ticker_pull_budget(2 * 960 + 1, 3), 1);
        assert_eq!(ticker_pull_budget(3 * 960, 3), 0);
        assert_eq!(ticker_pull_budget(4 * 960, 3), 0);
        // After the device drains one frame the next wake refills exactly one.
        assert_eq!(ticker_pull_budget(3 * 960 - 960, 3), 1);
    }

    #[test]
    fn playback_ring_level_min_max_always_contain_the_current_level() {
        let ring = PlaybackRing::new(6);
        ring.prefill_silence(3);
        // No recorded sample yet: an empty ring reports all zeros, never NaN.
        let empty = PlaybackRing::new(6).stats();
        assert_eq!(
            (
                empty.level_frames,
                empty.level_min_frames,
                empty.level_max_frames
            ),
            (0.0, 0.0, 0.0)
        );
        let mut frame = [0i16; FRAME_SAMPLES];
        frame[0] = 7;
        for _ in 0..2 {
            assert!(ring.write_frame(&frame));
        }
        // Drain part of a frame at a time: the callback-side low water is
        // never recorded by the producer, so stats() must fold in the live
        // level. Before the fix this reported level=2.5 while min=2.9.
        let mut chunk = [0i16; 480];
        for _ in 0..5 {
            ring.read_into(&mut chunk);
            let stats = ring.stats();
            assert!(
                stats.level_min_frames <= stats.level_frames
                    && stats.level_frames <= stats.level_max_frames,
                "invariant broken: min {} <= level {} <= max {}",
                stats.level_min_frames,
                stats.level_frames,
                stats.level_max_frames
            );
        }
        let after_drain = ring.stats();
        assert!(
            after_drain.level_min_frames < 2.9,
            "min must follow the drained level, got {}",
            after_drain.level_min_frames
        );
        assert!(after_drain.level_frames < 2.9);
        // Drain to empty: the live zero is reflected in both current and min.
        let mut rest = vec![0i16; ring.len_samples()];
        assert_eq!(ring.read_into(&mut rest), rest.len());
        let empty_now = ring.stats();
        assert_eq!(empty_now.level_frames, 0.0);
        assert_eq!(empty_now.level_min_frames, 0.0);
        assert!(empty_now.level_max_frames >= 5.0);
    }
}

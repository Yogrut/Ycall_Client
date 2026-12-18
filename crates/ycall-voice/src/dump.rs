//! Diagnostic WAV dumps used by the `call` example's `--dump-sent` and
//! `--dump-mix` flags.
//!
//! Both files are 48 kHz mono signed 16-bit PCM. The call threads never touch
//! a file: they `try_send` copyable frames into a small bounded channel and a
//! dedicated writer thread does all formatting and I/O. When the queue is full
//! the frame is dropped and counted (`dropped`); the call itself never blocks.
//!
//! * `--dump-sent`: every frame handed to the Opus encoder, in order (pre-roll
//!   frames included, PTT/VAD releases included). Frames skipped by the VAD or
//!   mute are zero-filled so the WAV sample position of each frame stays
//!   `frame_index * 960` (the capture clock). At the end it is padded to the
//!   total number of captured frames.
//! * `--dump-mix`: every mixed frame handed to the playback ring, one 20 ms
//!   frame per ticker tick; a gap in the ticker index is zero-filled.

use crate::codec::{FRAME_SAMPLES, SAMPLE_RATE};
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};

/// Bounded queue between the call threads and the WAV writer thread (frames).
pub(crate) const DUMP_QUEUE_FRAMES: usize = 256;
/// Bytes per 20 ms frame (960 i16 samples).
const FRAME_BYTES: u64 = (FRAME_SAMPLES * 2) as u64;

/// Shared dump counters (surfaced in `CallStats`).
#[derive(Debug, Default)]
pub struct DumpCounters {
    /// Frames actually written into the WAV (zero padding excluded).
    pub frames: AtomicU64,
    /// Frames dropped because the bounded queue was full (or disconnected).
    pub dropped: AtomicU64,
    /// Writer-side errors (I/O error, out-of-order index, wrong message kind).
    pub errors: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DumpKind {
    Sent,
    Mix,
}

impl DumpKind {
    fn label(self) -> &'static str {
        match self {
            Self::Sent => "dump-sent",
            Self::Mix => "dump-mix",
        }
    }
}

enum DumpMsg {
    Sent {
        index: u32,
        pcm: [i16; FRAME_SAMPLES],
    },
    Mix {
        index: u64,
        pcm: [i16; FRAME_SAMPLES],
    },
    Finish {
        total_frames: Option<u64>,
    },
}

/// Cheap cloneable producer side; one clone lives in the send task, one in the
/// ticker closure.
#[derive(Clone)]
pub(crate) struct DumpSink {
    tx: SyncSender<DumpMsg>,
    counters: Arc<DumpCounters>,
    kind: DumpKind,
}

impl DumpSink {
    fn try_send(&self, msg: DumpMsg) {
        match self.tx.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Queue one frame that is about to be handed to the encoder.
    pub(crate) fn sent(&self, index: u32, pcm: &[i16; FRAME_SAMPLES]) {
        debug_assert_eq!(self.kind, DumpKind::Sent);
        self.try_send(DumpMsg::Sent { index, pcm: *pcm });
    }

    /// Queue one mixed frame that is about to be written to the playback ring.
    pub(crate) fn mix(&self, index: u64, pcm: &[i16; FRAME_SAMPLES]) {
        debug_assert_eq!(self.kind, DumpKind::Mix);
        self.try_send(DumpMsg::Mix { index, pcm: *pcm });
    }
}

/// Owns the writer thread and the file. Dropping it finalizes the WAV.
pub(crate) struct DumpHandle {
    sink: DumpSink,
    join: Option<JoinHandle<()>>,
}

impl DumpHandle {
    /// Create `path` (truncate), write the RIFF header and spawn the writer.
    pub(crate) fn start_sent(
        path: &Path,
        counters: Arc<DumpCounters>,
    ) -> Result<(Self, DumpSink), String> {
        Self::start(path, DumpKind::Sent, counters)
    }

    /// Same as [`DumpHandle::start_sent`] for the mixed/playback dump.
    pub(crate) fn start_mix(
        path: &Path,
        counters: Arc<DumpCounters>,
    ) -> Result<(Self, DumpSink), String> {
        Self::start(path, DumpKind::Mix, counters)
    }

    fn start(
        path: &Path,
        kind: DumpKind,
        counters: Arc<DumpCounters>,
    ) -> Result<(Self, DumpSink), String> {
        let file = File::create(path).map_err(|error| {
            format!(
                "无法创建 {} WAV 文件 {}：{error}",
                kind.label(),
                path.display()
            )
        })?;
        let mut writer = BufWriter::new(file);
        write_wav_header(&mut writer, 0)
            .and_then(|()| writer.flush())
            .map_err(|error| {
                format!(
                    "无法写入 {} WAV 头 {}：{error}",
                    kind.label(),
                    path.display()
                )
            })?;
        let (tx, rx) = sync_channel::<DumpMsg>(DUMP_QUEUE_FRAMES);
        let thread_counters = counters.clone();
        let join = thread::Builder::new()
            .name(format!("ycall-{}", kind.label()))
            .spawn(move || writer_loop(writer, rx, kind, thread_counters))
            .map_err(|error| format!("无法启动 {} 写入线程：{error}", kind.label()))?;
        let sink = DumpSink { tx, counters, kind };
        let handle = Self {
            sink: sink.clone(),
            join: Some(join),
        };
        Ok((handle, sink))
    }

    /// Flush, patch the RIFF sizes and join the writer thread.
    ///
    /// For the sent dump `total_frames` is the number of captured frames: the
    /// WAV is zero-padded up to that capture-clock position. The mix dump
    /// ignores it.
    pub(crate) fn finish(mut self, total_frames: Option<u64>) {
        self.finish_inner(total_frames);
    }

    /// Producer-side handle clone (bounded `try_send`, never blocks).
    pub(crate) fn sink(&self) -> DumpSink {
        self.sink.clone()
    }

    fn finish_inner(&mut self, total_frames: Option<u64>) {
        if let Some(join) = self.join.take() {
            let _ = self.sink.tx.send(DumpMsg::Finish { total_frames });
            let _ = join.join();
        }
    }
}

impl Drop for DumpHandle {
    fn drop(&mut self) {
        self.finish_inner(None);
    }
}

fn wav_header(data_bytes: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32.saturating_add(data_bytes)).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    header[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    header[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

fn write_wav_header(writer: &mut impl Write, data_bytes: u32) -> io::Result<()> {
    writer.write_all(&wav_header(data_bytes))
}

fn write_pcm(writer: &mut impl Write, pcm: &[i16; FRAME_SAMPLES]) -> io::Result<()> {
    let mut bytes = [0u8; FRAME_SAMPLES * 2];
    for (chunk, sample) in bytes.chunks_exact_mut(2).zip(pcm.iter()) {
        chunk.copy_from_slice(&sample.to_le_bytes());
    }
    writer.write_all(&bytes)
}

fn write_zero_frames(writer: &mut impl Write, frames: u64) -> io::Result<()> {
    const SILENCE: [i16; FRAME_SAMPLES] = [0i16; FRAME_SAMPLES];
    for _ in 0..frames {
        write_pcm(writer, &SILENCE)?;
    }
    Ok(())
}

/// Write one indexed frame, zero-filling any gap before its target index.
/// Returns `false` when the writer should stop (I/O error).
fn write_indexed_frame(
    writer: &mut BufWriter<File>,
    written_frames: &mut u64,
    target: u64,
    pcm: &[i16; FRAME_SAMPLES],
    counters: &DumpCounters,
) -> bool {
    if target < *written_frames {
        // The call clock only moves forward; an out-of-order frame is a bug.
        counters.errors.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let pad = target - *written_frames;
    if pad > 0 {
        if write_zero_frames(writer, pad).is_err() {
            counters.errors.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        *written_frames = target;
    }
    if write_pcm(writer, pcm).is_err() {
        counters.errors.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    *written_frames += 1;
    counters.frames.fetch_add(1, Ordering::Relaxed);
    true
}

fn finalize_wav(writer: &mut BufWriter<File>, data_bytes: u64) -> io::Result<()> {
    let data_bytes = u32::try_from(data_bytes).unwrap_or(u32::MAX - 36);
    writer.flush()?;
    writer.seek(SeekFrom::Start(0))?;
    write_wav_header(writer, data_bytes)?;
    writer.flush()
}

fn writer_loop(
    mut writer: BufWriter<File>,
    rx: Receiver<DumpMsg>,
    kind: DumpKind,
    counters: Arc<DumpCounters>,
) {
    let mut written_frames: u64 = 0;
    loop {
        match rx.recv() {
            Ok(DumpMsg::Finish { total_frames }) => {
                if kind == DumpKind::Sent
                    && let Some(total) = total_frames
                    && total > written_frames
                {
                    if write_zero_frames(&mut writer, total - written_frames).is_ok() {
                        written_frames = total;
                    } else {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                break;
            }
            Ok(DumpMsg::Sent { index, pcm }) if kind == DumpKind::Sent => {
                if !write_indexed_frame(
                    &mut writer,
                    &mut written_frames,
                    u64::from(index),
                    &pcm,
                    &counters,
                ) {
                    break;
                }
            }
            Ok(DumpMsg::Mix { index, pcm }) if kind == DumpKind::Mix => {
                if !write_indexed_frame(&mut writer, &mut written_frames, index, &pcm, &counters) {
                    break;
                }
            }
            Ok(_) => {
                // A sink of the other kind (or a stray message): count it.
                counters.errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => break,
        }
    }
    let _ = finalize_wav(&mut writer, written_frames.saturating_mul(FRAME_BYTES));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_wav(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ycall-dump-test-{}-{id}-{tag}.wav",
            std::process::id()
        ))
    }

    fn solid(value: i16) -> [i16; FRAME_SAMPLES] {
        [value; FRAME_SAMPLES]
    }

    /// Parse our own 44-byte WAV: check the header fields and return i16 samples.
    fn parse_wav(path: &Path) -> (u16, u32, u16, Vec<i16>) {
        let bytes = std::fs::read(path).expect("read wav");
        assert!(bytes.len() >= 44, "wav too short: {}", bytes.len());
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            bytes.len() - 8
        );
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(
            u16::from_le_bytes(bytes[20..22].try_into().unwrap()),
            1,
            "PCM"
        );
        let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap());
        let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let byte_rate = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let block_align = u16::from_le_bytes(bytes[32..34].try_into().unwrap());
        let bits = u16::from_le_bytes(bytes[34..36].try_into().unwrap());
        assert_eq!(&bytes[36..40], b"data");
        let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        assert_eq!(data_len, bytes.len() - 44, "data chunk size");
        assert_eq!(channels, 1);
        assert_eq!(rate, 48_000);
        assert_eq!(bits, 16);
        assert_eq!(block_align, 2);
        assert_eq!(byte_rate, 96_000);
        let samples: Vec<i16> = bytes[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        (channels, rate, bits, samples)
    }

    fn frame_range(samples: &[i16], frame: usize) -> &[i16] {
        &samples[frame * FRAME_SAMPLES..(frame + 1) * FRAME_SAMPLES]
    }

    #[test]
    fn sent_dump_zero_fills_gaps_and_pads_to_the_capture_total() {
        let path = temp_wav("sent-gaps");
        let counters = Arc::new(DumpCounters::default());
        let (handle, sink) =
            DumpHandle::start_sent(&path, counters.clone()).expect("start sent dump");
        sink.sent(2, &solid(2));
        sink.sent(3, &solid(3));
        sink.sent(5, &solid(5));
        handle.finish(Some(8));

        let (channels, rate, bits, samples) = parse_wav(&path);
        assert_eq!((channels, rate, bits), (1, 48_000, 16));
        assert_eq!(
            samples.len(),
            8 * FRAME_SAMPLES,
            "padded to 8 capture frames"
        );
        assert!(frame_range(&samples, 0).iter().all(|&s| s == 0));
        assert!(frame_range(&samples, 1).iter().all(|&s| s == 0));
        assert!(frame_range(&samples, 2).iter().all(|&s| s == 2));
        assert!(frame_range(&samples, 3).iter().all(|&s| s == 3));
        assert!(
            frame_range(&samples, 4).iter().all(|&s| s == 0),
            "gap frame 4 zero-filled"
        );
        assert!(frame_range(&samples, 5).iter().all(|&s| s == 5));
        assert!(frame_range(&samples, 6).iter().all(|&s| s == 0));
        assert!(
            frame_range(&samples, 7).iter().all(|&s| s == 0),
            "trailing pad"
        );

        assert_eq!(counters.frames.load(Ordering::Relaxed), 3);
        assert_eq!(counters.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(counters.errors.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mix_dump_is_sequential_and_zero_fills_a_missing_tick() {
        let path = temp_wav("mix-gap");
        let counters = Arc::new(DumpCounters::default());
        let (handle, sink) =
            DumpHandle::start_mix(&path, counters.clone()).expect("start mix dump");
        sink.mix(0, &solid(10));
        // tick 1 was "dropped" (e.g. queue full): the writer zero-fills it.
        sink.mix(2, &solid(12));
        sink.mix(3, &solid(13));
        handle.finish(None);

        let (_, _, _, samples) = parse_wav(&path);
        assert_eq!(samples.len(), 4 * FRAME_SAMPLES);
        assert!(frame_range(&samples, 0).iter().all(|&s| s == 10));
        assert!(
            frame_range(&samples, 1).iter().all(|&s| s == 0),
            "missing tick zero-filled"
        );
        assert!(frame_range(&samples, 2).iter().all(|&s| s == 12));
        assert!(frame_range(&samples, 3).iter().all(|&s| s == 13));
        assert_eq!(counters.frames.load(Ordering::Relaxed), 3);
        assert_eq!(counters.errors.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sent_dump_skips_out_of_order_frames_and_can_finish_without_padding() {
        let path = temp_wav("sent-order");
        let counters = Arc::new(DumpCounters::default());
        let (handle, sink) =
            DumpHandle::start_sent(&path, counters.clone()).expect("start sent dump");
        sink.sent(4, &solid(40));
        sink.sent(1, &solid(10)); // older index: skipped + counted as an error
        handle.finish(None);

        let (_, _, _, samples) = parse_wav(&path);
        assert_eq!(samples.len(), 5 * FRAME_SAMPLES);
        assert!(samples[..4 * FRAME_SAMPLES].iter().all(|&s| s == 0));
        assert!(frame_range(&samples, 4).iter().all(|&s| s == 40));
        assert_eq!(counters.frames.load(Ordering::Relaxed), 1);
        assert_eq!(counters.errors.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dump_start_reports_a_bad_path() {
        let counters = Arc::new(DumpCounters::default());
        let path = temp_wav("missing-dir").join("nested").join("x.wav");
        let error = DumpHandle::start_sent(&path, counters)
            .err()
            .expect("bad path must fail");
        assert!(error.contains("dump-sent"), "error: {error}");
        assert!(error.contains("无法创建"), "error: {error}");
    }
}

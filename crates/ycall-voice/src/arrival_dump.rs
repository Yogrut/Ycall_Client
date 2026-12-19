//! `--dump-arrivals FILE.csv`: one row per received AUDIO frame, written by a
//! dedicated thread from a bounded queue. The receive task records the row
//! **before** `try_send` into the bounded receive queue, so a full receive
//! queue never loses trace rows (drops are still counted in `recv_queue_dropped`).
//!
//! This file is a real-voice-payload trace: it must not be committed. Put it
//! under `_smoke/` (gitignored) and note that `*.arrivals.csv` is ignored.

use crate::dump::DumpCounters;
use crate::replay::{ARRIVAL_CSV_HEADER, ArrivalRow};
use crate::session::AudioFrame;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};

/// Bounded queue between the receive task and the arrival CSV writer.
pub(crate) const ARRIVAL_QUEUE_ROWS: usize = 256;

enum ArrivalMsg {
    Row(ArrivalRow),
    Finish,
}

/// Cheap cloneable producer side owned by the receive task.
#[derive(Clone)]
pub(crate) struct ArrivalSink {
    tx: SyncSender<ArrivalMsg>,
    counters: Arc<DumpCounters>,
}

impl ArrivalSink {
    /// Record one received frame at `arrival_us` (monotonic µs from the first
    /// received frame). Never blocks; a full queue is counted as dropped.
    pub(crate) fn arrival(&self, arrival_us: u64, frame: &AudioFrame) {
        let row = ArrivalRow {
            arrival_us,
            seq: frame.seq,
            ts: frame.ts,
            epoch: frame.epoch,
            slot: frame.slot,
            payload: frame.bytes.clone(),
        };
        match self.tx.try_send(ArrivalMsg::Row(row)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Owns the writer thread and the CSV file; dropping it flushes and joins.
pub(crate) struct ArrivalDumpHandle {
    sink: ArrivalSink,
    join: Option<JoinHandle<()>>,
}

impl ArrivalDumpHandle {
    pub(crate) fn start(
        path: &Path,
        counters: Arc<DumpCounters>,
    ) -> Result<(Self, ArrivalSink), String> {
        let file = File::create(path).map_err(|error| {
            format!(
                "无法创建 dump-arrivals CSV 文件 {}：{error}",
                path.display()
            )
        })?;
        let mut writer = BufWriter::new(file);
        write_arrival_header(&mut writer)
            .and_then(|()| writer.flush())
            .map_err(|error| {
                format!("无法写入 dump-arrivals CSV 头 {}：{error}", path.display())
            })?;
        let (tx, rx) = sync_channel::<ArrivalMsg>(ARRIVAL_QUEUE_ROWS);
        let thread_counters = counters.clone();
        let join = thread::Builder::new()
            .name("ycall-dump-arrivals".into())
            .spawn(move || arrival_writer_loop(writer, rx, thread_counters))
            .map_err(|error| format!("无法启动 dump-arrivals 写入线程：{error}"))?;
        let sink = ArrivalSink { tx, counters };
        Ok((
            Self {
                sink: sink.clone(),
                join: Some(join),
            },
            sink,
        ))
    }

    pub(crate) fn sink(&self) -> ArrivalSink {
        self.sink.clone()
    }

    pub(crate) fn finish(mut self) {
        self.finish_inner();
    }

    fn finish_inner(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = self.sink.tx.send(ArrivalMsg::Finish);
            let _ = join.join();
        }
    }
}

impl Drop for ArrivalDumpHandle {
    fn drop(&mut self) {
        self.finish_inner();
    }
}

fn write_arrival_header(writer: &mut impl Write) -> std::io::Result<()> {
    writeln!(writer, "# ycall arrival trace v1")?;
    writeln!(
        writer,
        "# arrival_us = monotonic microseconds from the first received audio frame (recorded before the receive queue)"
    )?;
    writeln!(
        writer,
        "# payload_b64 = original Opus packet; slot = remote speaker slot"
    )?;
    writeln!(writer, "{ARRIVAL_CSV_HEADER}")
}

fn arrival_writer_loop(
    mut writer: BufWriter<File>,
    rx: Receiver<ArrivalMsg>,
    counters: Arc<DumpCounters>,
) {
    let mut last_arrival_us: Option<u64> = None;
    while let Ok(message) = rx.recv() {
        match message {
            ArrivalMsg::Row(row) => {
                if let Some(previous) = last_arrival_us
                    && row.arrival_us < previous
                {
                    counters.errors.fetch_add(1, Ordering::Relaxed);
                }
                last_arrival_us = Some(row.arrival_us);
                if writeln!(writer, "{}", row.to_csv_line()).is_err() {
                    counters.errors.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                counters.frames.fetch_add(1, Ordering::Relaxed);
            }
            ArrivalMsg::Finish => break,
        }
    }
    let _ = writer.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::parse_arrivals_csv;

    fn frame(seq: u16, slot: u8, payload: &[u8]) -> AudioFrame {
        AudioFrame {
            slot,
            priority: false,
            epoch: 7,
            seq,
            ts: u32::from(seq) * 960,
            bytes: payload.to_vec(),
        }
    }

    #[test]
    fn arrival_dump_writes_parseable_rows_with_payload_and_slot() {
        let path = std::env::temp_dir().join(format!(
            "ycall-arrivals-unit-{}-{}.arrivals.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let counters = Arc::new(DumpCounters::default());
        let (handle, sink) = ArrivalDumpHandle::start(&path, counters.clone()).unwrap();
        sink.arrival(0, &frame(10, 2, &[1, 2, 3]));
        sink.arrival(20_000, &frame(11, 2, &[4, 5]));
        sink.arrival(41_500, &frame(12, 3, &[6]));
        handle.finish();
        assert_eq!(counters.frames.load(Ordering::Relaxed), 3);
        assert_eq!(counters.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(counters.errors.load(Ordering::Relaxed), 0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# ycall arrival trace v1\n"));
        let trace = parse_arrivals_csv(&text).expect("dump must be parseable by replay");
        assert_eq!(trace.rows.len(), 3);
        assert_eq!(
            trace.rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
        assert_eq!(trace.rows[0].arrival_us, 0);
        assert_eq!(trace.rows[1].arrival_us, 20_000);
        assert_eq!(trace.rows[2].arrival_us, 41_500);
        assert_eq!(trace.rows[0].slot, 2);
        assert_eq!(trace.rows[2].slot, 3);
        assert_eq!(trace.rows[0].payload, vec![1, 2, 3]);
        assert_eq!(trace.rows[1].payload, vec![4, 5]);
        assert_eq!(trace.rows[2].payload, vec![6]);
        let _ = std::fs::remove_file(&path);
    }
}

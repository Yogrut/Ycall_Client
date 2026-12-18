//! Microphone → Opus encode → Opus decode → speaker echo test.
//!
//! This verifies the device path and end-to-end latency only: no network, no
//! GUI, no echo cancellation. **PLEASE WEAR HEADPHONES** — with speakers on,
//! the microphone picks up the speaker output and you get howling feedback.
//!
//! Run on Windows:
//!   cargo run -p ycall-audio --example echo
//!   cargo run -p ycall-audio --example echo -- --seconds 10
//!
//! Diagnostic options:
//!   --dump-raw       write raw interleaved capture callback samples (f32) → raw.wav
//!   --dump-48k       write the 48 kHz mono frames before encoding        → capture48k.wav
//!   --dump-decoded   write decoded PCM just before the playback ring     → decoded.wav
//!   --tone           do not use the microphone: send a 440 Hz sine into playback
//!   --no-opus        bypass Opus: captured PCM goes straight to playback
//!   --no-highpass    disable the 80 Hz DC-blocking high-pass (A/B comparison)
//!   --out-dir DIR    directory for the WAV dumps (default: current directory)
//!
//! Audio callbacks never allocate, lock, decode or touch the network; Opus
//! encode/decode runs on the echo worker thread and the tone uses the
//! water-level ticker (`AudioIo::spawn_ticker`).

#[cfg(not(windows))]
fn main() {
    eprintln!("ycall-audio 的 echo 示例只支持 Windows（WASAPI 设备后端）。");
}

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("echo 失败：{error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use ycall_audio::{AudioConfig, AudioIo};

    let args = parse_args()?;
    if args.tone {
        println!("==== Ycall 音频回声诊断（--tone：不走麦克风/Opus，直接向播放路径送 440 Hz）====");
        println!("提醒：请把音量调到舒适水平；本模式用于验证播放路径。");
    } else {
        println!("==== Ycall 音频回声测试（echo，不走网络）====");
        println!("⚠ 请戴耳机！外放会让麦克风收到扬声器声音并啸叫（反馈回路）。");
        println!("本示例只验证声卡链路：采集→Opus 编码→解码→播放；不做 AEC。");
    }

    let config = AudioConfig {
        raw_capture_tap: args.dump_raw && !args.tone,
        capture_highpass: !args.no_highpass,
        ..AudioConfig::default()
    };
    let io = Arc::new(if args.tone {
        // --tone does not use the microphone: open only the output stream.
        AudioIo::start_playback_only(config.clone())?
    } else {
        AudioIo::start(config.clone())?
    });

    if let Some(input) = io.input_info() {
        println!("输入设备: {}", input.name);
        println!("  原生 {} Hz / {} ch", input.sample_rate, input.channels);
        println!("  路径: {}", input.route);
    } else {
        println!("输入设备: （未打开；--tone 不使用麦克风）");
    }
    if let Some(output) = io.output_info() {
        println!("输出设备: {}", output.name);
        println!("  原生 {} Hz / {} ch", output.sample_rate, output.channels);
        println!("  路径: {}", output.route);
    } else {
        println!("输出设备: （未打开）");
    }
    println!(
        "音频配置: 采集队列 {} 帧、播放环容量 {} 帧、目标水位 {} 帧、水位轮询 {} ms",
        config.capture_queue_frames,
        config.playback_ring_frames,
        config.target_level_frames,
        config.ticker_poll_ms
    );
    if args.no_opus {
        println!("模式: --no-opus（旁路 Opus：采集 PCM 直接送播放）");
    }
    println!(
        "采集高通: {}",
        if args.no_highpass {
            "关闭（--no-highpass）"
        } else {
            "开：80 Hz 二阶 Butterworth 高通（直流/次声阻断）"
        }
    );
    if args.dump_raw && !args.tone {
        println!(
            "诊断输出 raw.wav → {}",
            args.out_dir.join("raw.wav").display()
        );
    }
    if args.dump_48k && !args.tone {
        println!(
            "诊断输出 capture48k.wav → {}",
            args.out_dir.join("capture48k.wav").display()
        );
    }
    if args.dump_decoded {
        println!(
            "诊断输出 decoded.wav → {}",
            args.out_dir.join("decoded.wav").display()
        );
    }

    let started = Instant::now();
    if args.tone {
        run_tone(&io, &args, started)?;
    } else {
        let stop = Arc::new(AtomicBool::new(false));
        let worker = spawn_capture_worker(io.clone(), args.clone(), stop.clone())?;
        let mut last_report = Instant::now();
        loop {
            if args.seconds > 0 && started.elapsed() >= Duration::from_secs(args.seconds) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            if last_report.elapsed() >= Duration::from_secs(1) {
                print_stats(&io, started.elapsed());
                last_report = Instant::now();
            }
        }
        stop.store(true, Ordering::Relaxed);
        let worker_result = worker
            .join()
            .map_err(|_| "echo 工作线程异常退出".to_owned())?;
        worker_result?;
        if args.seconds > 0 {
            print_stats(&io, started.elapsed());
        }
        if args.dump_raw {
            println!("raw tap 因队列满丢弃的样本数: {}", io.raw_tap_dropped());
        }
    }
    print_callback_timing(&io);
    print_stream_errors(&io);
    Ok(())
}

#[cfg(windows)]
#[derive(Clone)]
struct Args {
    seconds: u64,
    dump_raw: bool,
    dump_48k: bool,
    dump_decoded: bool,
    tone: bool,
    no_opus: bool,
    no_highpass: bool,
    out_dir: std::path::PathBuf,
}

#[cfg(windows)]
fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        seconds: 0,
        dump_raw: false,
        dump_48k: false,
        dump_decoded: false,
        tone: false,
        no_opus: false,
        no_highpass: false,
        out_dir: std::path::PathBuf::from("."),
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0usize;
    while index < raw.len() {
        let item = raw[index].as_str();
        index += 1;
        match item {
            "--seconds" => {
                let value = raw.get(index).ok_or("--seconds 缺少值")?;
                index += 1;
                args.seconds = value
                    .parse::<u64>()
                    .map_err(|_| format!("--seconds 需要正整数：{value}"))?;
            }
            "--out-dir" => {
                let value = raw.get(index).ok_or("--out-dir 缺少值")?;
                index += 1;
                args.out_dir = value.into();
            }
            "--dump-raw" => args.dump_raw = true,
            "--dump-48k" => args.dump_48k = true,
            "--dump-decoded" => args.dump_decoded = true,
            "--tone" => args.tone = true,
            "--no-opus" => args.no_opus = true,
            "--no-highpass" => args.no_highpass = true,
            "--help" | "-h" => {
                println!(
                    "用法: echo [--seconds N] [--tone] [--no-opus] [--no-highpass] [--dump-raw] [--dump-48k] [--dump-decoded] [--out-dir DIR]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    if args.tone && (args.dump_raw || args.dump_48k) {
        return Err("--tone 不使用麦克风，不能与 --dump-raw/--dump-48k 同用".into());
    }
    Ok(args)
}

#[cfg(windows)]
struct WavDump {
    writer: hound::WavWriter<std::io::BufWriter<std::fs::File>>,
    path: std::path::PathBuf,
}

#[cfg(windows)]
impl WavDump {
    fn create_i16(path: &std::path::Path, sample_rate: u32, channels: u16) -> Result<Self, String> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec)
            .map_err(|error| format!("无法创建 WAV {}：{error}", path.display()))?;
        Ok(Self {
            writer,
            path: path.to_path_buf(),
        })
    }

    fn create_f32(path: &std::path::Path, sample_rate: u32, channels: u16) -> Result<Self, String> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let writer = hound::WavWriter::create(path, spec)
            .map_err(|error| format!("无法创建 WAV {}：{error}", path.display()))?;
        Ok(Self {
            writer,
            path: path.to_path_buf(),
        })
    }

    fn write_i16(&mut self, sample: i16) -> Result<(), String> {
        self.writer
            .write_sample(sample)
            .map_err(|error| format!("写入 {} 失败：{error}", self.path.display()))
    }

    fn write_f32(&mut self, sample: f32) -> Result<(), String> {
        self.writer
            .write_sample(sample)
            .map_err(|error| format!("写入 {} 失败：{error}", self.path.display()))
    }

    fn finish(self) -> Result<(), String> {
        self.writer
            .finalize()
            .map_err(|error| format!("完成 {} 失败：{error}", self.path.display()))
    }
}

#[cfg(windows)]
fn spawn_capture_worker(
    io: std::sync::Arc<ycall_audio::AudioIo>,
    args: Args,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<std::thread::JoinHandle<Result<(), String>>, String> {
    std::thread::Builder::new()
        .name("ycall-echo-worker".into())
        .spawn(move || -> Result<(), String> {
            use std::sync::atomic::Ordering;
            use std::time::Duration;
            use ycall_audio::FRAME_SAMPLES;
            use ycall_voice::{VoiceDecoder, VoiceEncoder};

            let input = io
                .input_info()
                .cloned()
                .ok_or_else(|| "采集流未打开".to_owned())?;
            let mut raw_writer = if args.dump_raw {
                Some(WavDump::create_f32(
                    &args.out_dir.join("raw.wav"),
                    input.sample_rate,
                    input.channels,
                )?)
            } else {
                None
            };
            let mut capture_writer = if args.dump_48k {
                Some(WavDump::create_i16(
                    &args.out_dir.join("capture48k.wav"),
                    48_000,
                    1,
                )?)
            } else {
                None
            };
            let mut decoded_writer = if args.dump_decoded {
                Some(WavDump::create_i16(
                    &args.out_dir.join("decoded.wav"),
                    48_000,
                    1,
                )?)
            } else {
                None
            };

            let mut encoder = if args.no_opus {
                None
            } else {
                Some(VoiceEncoder::new()?)
            };
            let mut decoder = if args.no_opus {
                None
            } else {
                Some(VoiceDecoder::new()?)
            };
            let mut raw_buf: Vec<f32> = Vec::new();

            while !stop.load(Ordering::Relaxed) {
                if let Some(writer) = raw_writer.as_mut() {
                    raw_buf.clear();
                    io.drain_raw_f32(&mut raw_buf);
                    for &sample in &raw_buf {
                        writer.write_f32(sample)?;
                    }
                }
                match io.try_recv_capture() {
                    Some(frame) => {
                        if let Some(writer) = capture_writer.as_mut() {
                            for &sample in &frame {
                                writer.write_i16(sample)?;
                            }
                        }
                        let pcm: [i16; FRAME_SAMPLES] = match (encoder.as_mut(), decoder.as_mut()) {
                            (Some(encoder), Some(decoder)) => {
                                let packet = encoder.encode(&frame)?;
                                decoder.decode(Some(&packet))?
                            }
                            // --no-opus: captured PCM goes straight to playback.
                            _ => frame,
                        };
                        if let Some(writer) = decoded_writer.as_mut() {
                            for &sample in &pcm {
                                writer.write_i16(sample)?;
                            }
                        }
                        let _written = io.write_playback(&pcm);
                    }
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
            }
            // Make sure the raw tap is fully drained before finishing the WAV.
            if let Some(writer) = raw_writer.as_mut() {
                raw_buf.clear();
                io.drain_raw_f32(&mut raw_buf);
                for &sample in &raw_buf {
                    writer.write_f32(sample)?;
                }
            }
            if let Some(writer) = raw_writer {
                writer.finish()?;
            }
            if let Some(writer) = capture_writer {
                writer.finish()?;
            }
            if let Some(writer) = decoded_writer {
                writer.finish()?;
            }
            Ok(())
        })
        .map_err(|error| format!("无法启动 echo 工作线程：{error}"))
}

#[cfg(windows)]
struct Tone440 {
    phase: f64,
}

#[cfg(windows)]
impl Tone440 {
    fn new() -> Self {
        Self { phase: 0.0 }
    }

    fn next_frame(&mut self) -> [i16; ycall_audio::FRAME_SAMPLES] {
        let mut out = [0i16; ycall_audio::FRAME_SAMPLES];
        for slot in &mut out {
            let value = 0.25 * (self.phase * std::f64::consts::TAU).sin();
            *slot = (value * 32767.0).round() as i16;
            self.phase += 440.0 / 48_000.0;
            if self.phase >= 1.0 {
                self.phase -= 1.0;
            }
        }
        out
    }
}

#[cfg(windows)]
fn run_tone(
    io: &std::sync::Arc<ycall_audio::AudioIo>,
    args: &Args,
    started: std::time::Instant,
) -> Result<(), String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    let decode_dump = if args.dump_decoded {
        Some(std::sync::Arc::new(Mutex::new(Some(WavDump::create_i16(
            &args.out_dir.join("decoded.wav"),
            48_000,
            1,
        )?))))
    } else {
        None
    };

    let dump_in_tick = decode_dump.clone();
    let mut tone = Tone440::new();
    let ticker = io.spawn_ticker(move || {
        let frame = tone.next_frame();
        if let Some(dump) = &dump_in_tick
            && let Ok(mut guard) = dump.lock()
            && let Some(writer) = guard.as_mut()
        {
            for &sample in &frame {
                let _ = writer.write_i16(sample);
            }
        }
        frame
    })?;

    let mut last_report = Instant::now();
    loop {
        if args.seconds > 0 && started.elapsed() >= Duration::from_secs(args.seconds) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        if last_report.elapsed() >= Duration::from_secs(1) {
            print_stats(io, started.elapsed());
            last_report = Instant::now();
        }
    }
    drop(ticker);
    if args.seconds > 0 {
        print_stats(io, started.elapsed());
    }
    if let Some(dump) = decode_dump
        && let Ok(mut guard) = dump.lock()
        && let Some(writer) = guard.take()
    {
        writer.finish()?;
    }
    Ok(())
}

#[cfg(windows)]
fn print_callback_timing(io: &ycall_audio::AudioIo) {
    let stats = io.stats();
    let input_rate = io
        .input_info()
        .map_or(48_000, |info| info.sample_rate.max(1));
    let output_rate = io
        .output_info()
        .map_or(48_000, |info| info.sample_rate.max(1));
    let rows = [
        (
            "输入",
            stats.input_callback_timing,
            input_rate,
            stats.input_callback_frames_min,
            stats.input_callback_frames_max,
        ),
        (
            "输出",
            stats.output_callback_timing,
            output_rate,
            stats.output_callback_frames_min,
            stats.output_callback_frames_max,
        ),
    ];
    for (label, timing, rate, frames_min, frames_max) in rows {
        if timing.count == 0 {
            println!("{label}回调耗时: 无回调");
            continue;
        }
        let avg_ms = timing.avg_ns() as f64 / 1_000_000.0;
        let max_ms = timing.max_ns as f64 / 1_000_000.0;
        let buffer_min_ms = frames_min as f64 / rate as f64 * 1000.0;
        let buffer_max_ms = frames_max as f64 / rate as f64 * 1000.0;
        println!(
            "{label}回调耗时: 次数 {}，平均 {:.3} ms，最大 {:.3} ms，超过缓冲一半 {} / {} 次（单次缓冲 {}–{} 帧 = {:.2}–{:.2} ms）",
            timing.count,
            avg_ms,
            max_ms,
            timing.over_half_count,
            timing.count,
            frames_min,
            frames_max,
            buffer_min_ms,
            buffer_max_ms
        );
    }
}

#[cfg(windows)]
fn print_stream_errors(io: &ycall_audio::AudioIo) {
    let total = io.stats().stream_errors;
    let events = io.stream_error_events();
    let dropped = io.stream_error_events_dropped();
    if total == 0 {
        println!("stream_errors: 0（本次没有流错误）");
        return;
    }
    println!(
        "stream_errors: {}（记录 {} 条，固定日志溢出丢弃 {} 条）：",
        total,
        events.len(),
        dropped
    );
    for event in &events {
        let seconds = event.elapsed_ms as f32 / 1000.0;
        match &event.message {
            Some(text) => println!(
                "  - 第 {:.2} s，{}流，{}：{}",
                seconds, event.stream, event.kind, text
            ),
            None => println!(
                "  - 第 {:.2} s，{}流，{}（cpal 未提供描述文本）",
                seconds, event.stream, event.kind
            ),
        }
    }
}

#[cfg(windows)]
fn print_stats(io: &ycall_audio::AudioIo, elapsed: std::time::Duration) {
    let stats = io.stats();
    let input_rate = io.input_info().map_or(48_000, |info| info.sample_rate);
    let output_rate = io.output_info().map_or(48_000, |info| info.sample_rate);
    println!(
        "[{:.1}s] 捕获帧 {}（丢帧 {}）| underrun {} | stream_errors {} | 环水位 {:.2} 帧（min {:.2} / max {:.2}）| 写入 {} 帧 / 满丢弃 {}",
        elapsed.as_secs_f32(),
        stats.captured_frames,
        stats.capture_dropped_frames,
        stats.underruns,
        stats.stream_errors,
        stats.ring_level_frames,
        stats.ring_level_min_frames,
        stats.ring_level_max_frames,
        stats.playback_written_frames,
        stats.playback_overflow_frames,
    );
    println!(
        "  回调缓冲帧数: 输入 [min {} / max {} / last {}]；输出 [min {} / max {} / last {}]",
        stats.input_callback_frames_min,
        stats.input_callback_frames_max,
        stats.input_callback_frames_last,
        stats.output_callback_frames_min,
        stats.output_callback_frames_max,
        stats.output_callback_frames_last,
    );

    // Rough chain latency estimate: 20 ms capture frame + capture device
    // callback buffer + ring target level + output device callback buffer +
    // resampler delays. It excludes OS scheduling jitter and Opus time.
    let capture_frame_ms = 20.0f32;
    let input_cb_ms = stats.input_callback_frames_last as f32 / input_rate.max(1) as f32 * 1000.0;
    let output_cb_ms =
        stats.output_callback_frames_last as f32 / output_rate.max(1) as f32 * 1000.0;
    let ring_target_ms = 3.0 * 20.0;
    let input_delay_ms = io.input_resampler_delay_frames() as f32 / 48_000.0 * 1000.0;
    let output_delay_ms =
        io.output_resampler_delay_frames() as f32 / output_rate.max(1) as f32 * 1000.0;
    let estimated = capture_frame_ms
        + input_cb_ms
        + ring_target_ms
        + output_cb_ms
        + input_delay_ms
        + output_delay_ms;
    println!(
        "  估算链路延迟 ≈ {:.0} ms（20 采集帧 + {:.1} 采集回调 + {:.0} 环目标水位 + {:.1} 播放回调 + {:.1} 重采样；不含调度与编码耗时）",
        estimated,
        input_cb_ms,
        ring_target_ms,
        output_cb_ms,
        input_delay_ms + output_delay_ms
    );
}

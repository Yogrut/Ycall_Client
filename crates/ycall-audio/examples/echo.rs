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
//! `--seconds N` prints statistics for N seconds and exits (default: run until
//! closed). Audio callbacks never allocate, lock, decode or touch the network;
//! Opus encode/decode runs on the echo worker thread.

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
    use ycall_voice::{FRAME_SAMPLES, VoiceDecoder, VoiceEncoder};

    let mut seconds = 0u64;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--seconds" => {
                let value = args.next().ok_or("--seconds 缺少值")?;
                seconds = value
                    .parse::<u64>()
                    .map_err(|_| format!("--seconds 需要正整数：{value}"))?;
            }
            "--help" | "-h" => {
                println!("用法: echo [--seconds N]");
                return Ok(());
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }

    println!("==== Ycall 音频回声测试（echo，不走网络）====");
    println!("⚠ 请戴耳机！外放会让麦克风收到扬声器声音并啸叫（反馈回路）。");
    println!("本示例只验证声卡链路：采集→Opus 编码→解码→播放；不做 AEC。");

    let config = AudioConfig::default();
    let io = Arc::new(AudioIo::start(config.clone())?);

    let input = io.input_info();
    let output = io.output_info();
    println!("输入设备: {}", input.name);
    println!("  原生 {} Hz / {} ch", input.sample_rate, input.channels);
    println!("  路径: {}", input.route);
    println!("输出设备: {}", output.name);
    println!("  原生 {} Hz / {} ch", output.sample_rate, output.channels);
    println!("  路径: {}", output.route);
    println!(
        "音频配置: 采集队列 {} 帧、播放环容量 {} 帧、目标水位 {} 帧、水位轮询 {} ms",
        config.capture_queue_frames,
        config.playback_ring_frames,
        config.target_level_frames,
        config.ticker_poll_ms
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = stop.clone();
    let io_worker = io.clone();
    let worker = std::thread::Builder::new()
        .name("ycall-echo-worker".into())
        .spawn(move || -> Result<(), String> {
            // Opus encode/decode stays on this ordinary worker thread, never in
            // the audio callback.
            let mut encoder = VoiceEncoder::new()?;
            let mut decoder = VoiceDecoder::new()?;
            while !stop_worker.load(Ordering::Relaxed) {
                match io_worker.try_recv_capture() {
                    Some(frame) => {
                        let packet = encoder.encode(&frame)?;
                        let pcm: [i16; FRAME_SAMPLES] = decoder.decode(Some(&packet))?;
                        // The playback ring is the only handoff into the audio
                        // callback; it is lock-free.
                        let _written = io_worker.write_playback(&pcm);
                    }
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
            }
            Ok(())
        })
        .map_err(|error| format!("无法启动 echo 工作线程：{error}"))?;

    let started = Instant::now();
    let mut last_report = Instant::now();
    loop {
        if seconds > 0 && started.elapsed() >= Duration::from_secs(seconds) {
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
    if seconds > 0 {
        print_stats(&io, started.elapsed());
    }
    Ok(())
}

#[cfg(windows)]
fn print_stats(io: &ycall_audio::AudioIo, elapsed: std::time::Duration) {
    let stats = io.stats();
    let input = io.input_info();
    let output = io.output_info();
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
    let input_cb_ms =
        stats.input_callback_frames_last as f32 / input.sample_rate.max(1) as f32 * 1000.0;
    let output_cb_ms =
        stats.output_callback_frames_last as f32 / output.sample_rate.max(1) as f32 * 1000.0;
    let ring_target_ms = 3.0 * 20.0;
    let input_delay_ms = io.input_resampler_delay_frames() as f32 / 48_000.0 * 1000.0;
    let output_delay_ms =
        io.output_resampler_delay_frames() as f32 / output.sample_rate.max(1) as f32 * 1000.0;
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

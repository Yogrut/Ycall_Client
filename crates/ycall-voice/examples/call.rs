//! 5a command-line call example: joins a voice channel on a real
//! `feat/voice-v2` server and runs the real audio path there and back.
//!
//!   cargo run --release -p ycall-voice --example call -- \
//!     --server http://127.0.0.1:3040 --channel 语音 --nickname alice
//!
//! Optional: `--data-dir DIR` (default `%LOCALAPPDATA%\Ycall\Desktop`),
//! `--seconds N` (run N seconds after Live, then stop; default: until Ctrl+C).
//!
//! Flow: Connection → Join voice channel → `Command::Voice` → VoiceCall
//! observes the Connection's `voice_endpoint` event → Noise handshake →
//! `controls{send:true,receive:true}` → `AudioIo` capture/playback + ticker.
//! No GPUI involved.

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "call 示例需要 Windows 音频设备（ycall-audio::AudioIo）。\
         无声卡环境可用 FakeAudio 集成测试：cargo test -p ycall-voice --test call -- --ignored"
    );
}

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("call 失败：{error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("无法创建 tokio 运行时：{error}"))?;
    runtime.block_on(run_async())
}

#[cfg(windows)]
struct Args {
    server: String,
    channel: String,
    nickname: String,
    data_dir: std::path::PathBuf,
    seconds: u64,
}

#[cfg(windows)]
fn default_data_dir() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Ycall")
        .join("Desktop")
}

#[cfg(windows)]
fn parse_args() -> Result<Args, String> {
    let mut server: Option<String> = None;
    let mut channel: Option<String> = None;
    let mut nickname: Option<String> = None;
    let mut data_dir: Option<std::path::PathBuf> = None;
    let mut seconds = 0u64;
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0usize;
    while index < raw.len() {
        let item = raw[index].as_str();
        index += 1;
        match item {
            "--server" => {
                server = Some(raw.get(index).ok_or("--server 缺少地址")?.clone());
                index += 1;
            }
            "--channel" => {
                channel = Some(
                    raw.get(index)
                        .ok_or("--channel 缺少频道 id 或名称")?
                        .clone(),
                );
                index += 1;
            }
            "--nickname" => {
                nickname = Some(raw.get(index).ok_or("--nickname 缺少昵称")?.clone());
                index += 1;
            }
            "--data-dir" => {
                data_dir = Some(raw.get(index).ok_or("--data-dir 缺少目录")?.into());
                index += 1;
            }
            "--seconds" => {
                let value = raw.get(index).ok_or("--seconds 缺少值")?;
                index += 1;
                seconds = value
                    .parse::<u64>()
                    .map_err(|_| format!("--seconds 需要正整数：{value}"))?;
            }
            "--help" | "-h" => {
                println!(
                    "用法: call --server http://HOST:PORT --channel <语音频道 id 或名称> --nickname <昵称> [--data-dir DIR] [--seconds N]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    let server = server.ok_or("缺少 --server")?;
    let server = ycall_core::origin(&server)?;
    let channel = channel.ok_or("缺少 --channel")?;
    if channel.trim().is_empty() {
        return Err("--channel 不能为空".into());
    }
    let nickname = nickname.ok_or("缺少 --nickname")?;
    if nickname.trim().is_empty() || nickname.chars().count() > 64 {
        return Err("请输入有效昵称（1–64 个字符）".into());
    }
    Ok(Args {
        server,
        channel,
        nickname,
        data_dir: data_dir.unwrap_or_else(default_data_dir),
        seconds,
    })
}

#[cfg(windows)]
async fn wait_status(
    connection: &ycall_core::Connection,
    what: &str,
    timeout: std::time::Duration,
    predicate: impl Fn(&ycall_core::Status) -> bool,
) -> Result<ycall_core::Status, String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last_message = String::new();
    loop {
        if let Some(status) = connection.status_since(0) {
            if status.phase == "disconnected" {
                return Err(format!("{what}：连接已断开（{}）", status.message));
            }
            last_message = status.message.clone();
            if predicate(&status) {
                return Ok(status);
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("{what} 超时：{last_message}"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(windows)]
async fn run_async() -> Result<(), String> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ycall_core::{
        Bookmark, ChannelKind, Command, Connection, Identity, Status, bookmark_options, platform,
    };
    use ycall_voice::{CallConfig, CallPhase, VoiceCall};

    let args = parse_args()?;
    println!("==== Ycall 语音通话（5a CLI，直连语音服务端）====");
    println!("⚠ 请戴耳机：本示例使用默认麦克风和默认输出设备，外放可能啸叫/回声。");
    println!("服务器: {}", args.server);
    println!("频道: {}", args.channel);
    println!("昵称: {}", args.nickname);

    std::fs::create_dir_all(&args.data_dir)
        .map_err(|error| format!("无法创建数据目录 {}：{error}", args.data_dir.display()))?;
    let identity = Identity::load(&args.data_dir, platform())?;
    println!("身份 UID: {}", identity.uid);

    let bookmark = Bookmark {
        address: args.server.clone(),
        nickname: args.nickname.clone(),
        default_channel: args.channel.clone(),
        ..Bookmark::default()
    };
    let options = bookmark_options(&bookmark, platform())?;
    let connection = Arc::new(Connection::start(args.data_dir.clone(), options)?);

    let welcome = wait_status(
        &connection,
        "连接服务器",
        Duration::from_secs(15),
        |status: &Status| status.phase == "connected" && status.snapshot.is_some(),
    )
    .await?;
    let snapshot = welcome.snapshot.as_ref().expect("snapshot checked");
    let voice_channels: Vec<&ycall_core::Channel> = snapshot
        .channels
        .iter()
        .filter(|channel| channel.kind == ChannelKind::Voice)
        .collect();
    let target = voice_channels
        .iter()
        .find(|channel| channel.id == args.channel || channel.name == args.channel)
        .copied()
        .ok_or_else(|| {
            let names: Vec<String> = voice_channels
                .iter()
                .map(|channel| format!("{}（id={}）", channel.name, channel.id))
                .collect();
            format!(
                "找不到语音频道 `{}`；服务器上的语音频道: {}",
                args.channel,
                if names.is_empty() {
                    "（无）".to_owned()
                } else {
                    names.join("、")
                }
            )
        })?;
    println!("进入语音频道: {}（id={}）", target.name, target.id);

    if welcome.channel_id() != target.id {
        connection.send(Command::Join {
            channel: target.id.clone(),
            password: String::new(),
        })?;
        wait_status(
            &connection,
            "加入语音频道",
            Duration::from_secs(15),
            |status: &Status| status.channel_id() == target.id,
        )
        .await?;
    }

    // Ask the server for the native voice endpoint; VoiceCall observes the
    // resulting Connection `voice_endpoint` event and takes over from there.
    connection.send(Command::Voice {
        request: "call".into(),
    })?;

    let call = VoiceCall::start(connection.clone(), identity, CallConfig::default(), || {
        ycall_audio::AudioIo::start(ycall_audio::AudioConfig::default())
    })?;
    call.wait_live(Duration::from_secs(20))?;
    println!("通话已接通（Live），开始每秒统计…");

    let live_start = Instant::now();
    let mut last_report = Instant::now();
    let mut previous = call.stats();
    let mut exit_error: Option<String> = None;

    loop {
        let mut force_stop = false;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("收到 Ctrl+C，正在停止…");
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        if last_report.elapsed() >= Duration::from_millis(900) {
            let current = call.stats();
            let elapsed = live_start.elapsed().as_secs_f64();
            print_stats(
                elapsed,
                last_report.elapsed().as_secs_f64(),
                &previous,
                &current,
            );
            previous = current;
            last_report = Instant::now();
        }
        if args.seconds > 0 && live_start.elapsed() >= Duration::from_secs(args.seconds) {
            force_stop = true;
        }
        match call.phase() {
            CallPhase::Stopped | CallPhase::Failed => {
                exit_error = call.last_error();
                break;
            }
            _ => {}
        }
        if force_stop {
            break;
        }
    }

    let final_stats = call.stats();
    call.stop();
    drop(connection);
    match exit_error {
        Some(error) => {
            println!(
                "通话已终止：{error}（发送 {} 帧，接收 {} 帧）",
                final_stats.sent_frames, final_stats.recv_frames
            );
            Err(error)
        }
        None => {
            println!(
                "通话结束：发送 {} 帧，接收 {} 帧；丢包 late {} / overflow {} / duplicates {}；PLC {}，FEC {}；underrun {}；stream_errors {}",
                final_stats.sent_frames,
                final_stats.recv_frames,
                final_stats.mixer_totals.late,
                final_stats.mixer_totals.overflow_dropped,
                final_stats.mixer_totals.duplicates,
                final_stats.mixer_totals.plc_frames,
                final_stats.mixer_totals.fec_recovered,
                final_stats.underruns,
                final_stats.stream_errors,
            );
            Ok(())
        }
    }
}

#[cfg(windows)]
fn print_stats(
    elapsed: f64,
    delta_seconds: f64,
    previous: &ycall_voice::CallStats,
    current: &ycall_voice::CallStats,
) {
    let sent_delta = current.sent_frames.saturating_sub(previous.sent_frames);
    let recv_delta = current.recv_frames.saturating_sub(previous.recv_frames);
    let sent_rate = sent_delta as f64 / delta_seconds.max(0.001);
    let recv_rate = recv_delta as f64 / delta_seconds.max(0.001);
    let target = match current.jitter_target_delay_ms {
        Some(ms) => format!("{ms} ms"),
        None => "—".to_owned(),
    };
    println!(
        "[{:6.1}s] {} | 发送 {:.0}/s（累计 {}）| 接收 {:.0}/s（累计 {}，队列丢弃 {}）| 丢包: late {} / overflow {} / dup {} | PLC {} / FEC {} / silence {} | 抖动目标 {}，缓冲 {} 包（最大 {}）| 水位 {:.2} 帧（min {:.2} / max {:.2}）| underrun {} | capture 丢帧 {} | 错误 send {} / encode {} / recv {} | stream_errors {} | mute={} deafen={}",
        elapsed,
        current.phase.name(),
        sent_rate,
        current.sent_frames,
        recv_rate,
        current.recv_frames,
        current.recv_queue_dropped,
        current.mixer_totals.late,
        current.mixer_totals.overflow_dropped,
        current.mixer_totals.duplicates,
        current.mixer_totals.plc_frames,
        current.mixer_totals.fec_recovered,
        current.mixer_totals.silence_ticks,
        target,
        current.jitter_buffered_packets,
        current.jitter_buffered_packets_max,
        current.ring_level_frames,
        current.ring_level_min_frames,
        current.ring_level_max_frames,
        current.underruns,
        current.capture_dropped_frames,
        current.send_errors,
        current.encode_errors,
        current.recv_errors,
        current.stream_errors,
        current.muted,
        current.deafened,
    );
}

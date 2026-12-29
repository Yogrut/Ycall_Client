//! 5a command-line call example: joins a voice channel on a real
//! `feat/tls-server` server and runs the real audio path there and back.
//!
//!   cargo run --release -p ycall-voice --example call -- \
//!     --server voice.example --channel 语音 --nickname alice
//!
//! Optional: `--data-dir DIR` (default `%LOCALAPPDATA%\Ycall\Desktop`),
//! `--seconds N` (run N seconds after Live, then stop; default: until Ctrl+C).
//! TLS trust: default first use silently remembers the SPKI fingerprint and
//! prints one line; `--confirm-new-servers` asks for `y` on first use.
//! Fingerprint/UUID changes always show a prominent old/new warning and need
//! explicit `y`; auto reconnect never accepts changes. `--trust-fingerprint
//! <43>` presets first use, `--reset-pin <uuid>` explicitly forgets a UUID's
//! pins. HTTP/WS needs `--allow-insecure` and is accepted only for loopback.
//! `--server` accepts a hostname/IP with an optional port (default https, and
//! the client's default control port when omitted) or an explicit https/wss URL.
//!
//! 5b options: `--list-devices`, `--input-device NAME`, `--output-device NAME`,
//! `--ptt` (hold SPACE to talk), `--no-vad`, `--vad-threshold N`,
//! `--vad-hangover-ms N`, `--ptt-release-ms N`.
//!
//! 5c options: `--dump-sent FILE.wav` (frames actually handed to the Opus
//! encoder, pre-roll included, skipped frames zero-filled on the capture
//! clock) and `--dump-mix FILE.wav` (mixed PCM handed to the playback ring).
//!
//! 5d-2a options (defaults unchanged): `--playback-target-frames N`,
//! `--jitter-base-ms N`, `--jitter-min-ms N`, `--jitter-adaptive F`,
//! `--jitter-smoothing N`, and `--dump-arrivals FILE.csv` (one CSV row per
//! received AUDIO frame, recorded before the recv queue; contains real Opus
//! payloads — keep it under `_smoke/` and never commit it).
//!
//! Flow: Connection → Join voice channel → `Command::Voice` → VoiceCall
//! observes the Connection's `voice_endpoint` event → Noise handshake →
//! `controls{send:true,receive:true}` → `AudioIo` capture/playback + ticker.
//! No GPUI involved.
//!
//! Chat smoke CLI (Windows): `call chat <identity|limits|send|history|watch|
//! upload|publish|thumbnail|preview|download> [...]`. Run `call chat --help`
//! for the full option list; voice options and behaviour are unchanged.

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "call 示例需要 Windows 音频设备（ycall-audio::AudioIo）。\
         无声卡环境可用 FakeAudio 集成测试：cargo test -p ycall-voice --test call -- --ignored"
    );
}

#[cfg(windows)]
#[path = "call/chat.rs"]
mod chat;

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("call 失败：{error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("无法创建 tokio 运行时：{error}"))?;
    if args.first().map(String::as_str) == Some("chat") {
        runtime.block_on(chat::run(&args[1..]))
    } else {
        runtime.block_on(run_async())
    }
}

#[cfg(windows)]
struct Args {
    server: String,
    channel: String,
    nickname: String,
    data_dir: std::path::PathBuf,
    seconds: u64,
    list_devices: bool,
    input_device: Option<String>,
    output_device: Option<String>,
    ptt: bool,
    no_vad: bool,
    vad_threshold: u16,
    vad_hangover_ms: u32,
    ptt_release_ms: u32,
    playback_target_frames: usize,
    jitter_base_ms: u32,
    jitter_min_ms: u32,
    jitter_adaptive: f64,
    jitter_smoothing: f64,
    jitter_target: ycall_voice::TargetMode,
    jitter_quantile: f64,
    jitter_slow_forgetting: f64,
    jitter_fast_forgetting: f64,
    jitter_hist_min: u32,
    jitter_warmup_packets: u32,
    jitter_warmup_jump: u32,
    jitter_end_grace_ms: u32,
    catchup: ycall_voice::jitter::CatchupConfig,
    dump_sent: Option<std::path::PathBuf>,
    dump_mix: Option<std::path::PathBuf>,
    dump_arrivals: Option<std::path::PathBuf>,
    no_reconnect: bool,
    reconnect_timeout_ms: u64,
    fec: ycall_voice::FecConfig,
    allow_insecure: bool,
    trust_fingerprint: Option<String>,
    reset_pin: Option<String>,
    confirm_new_servers: bool,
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
    let mut list_devices = false;
    let mut input_device: Option<String> = None;
    let mut output_device: Option<String> = None;
    let mut ptt = false;
    let mut no_vad = false;
    let mut vad_threshold = ycall_voice::call::DEFAULT_VAD_RMS_THRESHOLD;
    let mut vad_hangover_ms = 300u32;
    let mut ptt_release_ms = ycall_voice::call::DEFAULT_PTT_RELEASE_DELAY_MS;
    let mut playback_target_frames = 3usize;
    let mut jitter_base_ms = ycall_voice::jitter::DEFAULT_BASE_DELAY_MS;
    let mut jitter_min_ms = ycall_voice::jitter::DEFAULT_MIN_DELAY_MS;
    let mut jitter_min_explicit = false;
    let mut jitter_adaptive = ycall_voice::jitter::DEFAULT_ADAPTIVE_FACTOR;
    let mut jitter_smoothing = ycall_voice::jitter::DEFAULT_JITTER_SMOOTHING;
    let mut jitter_target = ycall_voice::jitter::DEFAULT_TARGET_MODE;
    let mut jitter_quantile = ycall_voice::jitter::DEFAULT_HISTOGRAM_QUANTILE;
    let mut jitter_slow_forgetting = ycall_voice::jitter::DEFAULT_HISTOGRAM_SLOW_FORGETTING;
    let mut jitter_fast_forgetting = ycall_voice::jitter::DEFAULT_HISTOGRAM_FAST_FORGETTING;
    let mut jitter_hist_min = ycall_voice::jitter::DEFAULT_HISTOGRAM_MIN_PACKETS;
    let mut jitter_warmup_packets = ycall_voice::jitter::DEFAULT_WARMUP_PACKETS;
    let mut jitter_warmup_jump = ycall_voice::jitter::DEFAULT_WARMUP_JUMP_FRAMES;
    let mut jitter_end_grace_ms = ycall_voice::jitter::DEFAULT_END_GRACE_MS;
    let mut catchup = ycall_voice::jitter::CatchupConfig::default();
    let mut dump_sent: Option<std::path::PathBuf> = None;
    let mut dump_mix: Option<std::path::PathBuf> = None;
    let mut dump_arrivals: Option<std::path::PathBuf> = None;
    let mut no_reconnect = false;
    let mut reconnect_timeout_ms = ycall_core::ReconnectPolicy::default().total_timeout_ms;
    let mut fec_enabled = ycall_voice::FecConfig::default().enabled;
    let mut fec_loss_perc = ycall_voice::fec::DEFAULT_FEC_FIXED_LOSS_PERC;
    let mut allow_insecure = false;
    let mut trust_fingerprint: Option<String> = None;
    let mut reset_pin: Option<String> = None;
    let mut confirm_new_servers = false;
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
            "--list-devices" => list_devices = true,
            "--input-device" => {
                input_device = Some(raw.get(index).ok_or("--input-device 缺少名称")?.clone());
                index += 1;
            }
            "--output-device" => {
                output_device = Some(raw.get(index).ok_or("--output-device 缺少名称")?.clone());
                index += 1;
            }
            "--ptt" => ptt = true,
            "--no-vad" => no_vad = true,
            "--vad-threshold" => {
                let value = raw.get(index).ok_or("--vad-threshold 缺少值")?;
                index += 1;
                vad_threshold = value
                    .parse::<u16>()
                    .map_err(|_| format!("--vad-threshold 需要 0..65535 的整数：{value}"))?;
            }
            "--vad-hangover-ms" => {
                let value = raw.get(index).ok_or("--vad-hangover-ms 缺少值")?;
                index += 1;
                vad_hangover_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--vad-hangover-ms 需要整数：{value}"))?;
            }
            "--ptt-release-ms" => {
                let value = raw.get(index).ok_or("--ptt-release-ms 缺少值")?;
                index += 1;
                ptt_release_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--ptt-release-ms 需要整数：{value}"))?;
            }
            "--playback-target-frames" => {
                let value = raw.get(index).ok_or("--playback-target-frames 缺少值")?;
                index += 1;
                playback_target_frames = value
                    .parse::<usize>()
                    .map_err(|_| format!("--playback-target-frames 需要整数：{value}"))?;
            }
            "--jitter-base-ms" => {
                let value = raw.get(index).ok_or("--jitter-base-ms 缺少值")?;
                index += 1;
                jitter_base_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-base-ms 需要整数：{value}"))?;
            }
            "--jitter-min-ms" => {
                let value = raw.get(index).ok_or("--jitter-min-ms 缺少值")?;
                index += 1;
                jitter_min_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-min-ms 需要整数：{value}"))?;
                jitter_min_explicit = true;
            }
            "--jitter-adaptive" => {
                let value = raw.get(index).ok_or("--jitter-adaptive 缺少值")?;
                index += 1;
                jitter_adaptive = value
                    .parse::<f64>()
                    .map_err(|_| format!("--jitter-adaptive 需要数字：{value}"))?;
            }
            "--jitter-smoothing" => {
                let value = raw.get(index).ok_or("--jitter-smoothing 缺少值")?;
                index += 1;
                jitter_smoothing = value
                    .parse::<f64>()
                    .map_err(|_| format!("--jitter-smoothing 需要数字：{value}"))?;
            }
            "--jitter-target" => {
                let value = raw.get(index).ok_or("--jitter-target 缺少值")?;
                index += 1;
                jitter_target = match value.to_ascii_lowercase().as_str() {
                    "ewma" => ycall_voice::TargetMode::Ewma,
                    "hist" | "histogram" => ycall_voice::TargetMode::Histogram,
                    _ => return Err(format!("--jitter-target 需为 ewma 或 hist：{value}")),
                };
            }
            "--jitter-quantile" => {
                let value = raw.get(index).ok_or("--jitter-quantile 缺少值")?;
                index += 1;
                jitter_quantile = value
                    .parse::<f64>()
                    .map_err(|_| format!("--jitter-quantile 需要数字：{value}"))?;
            }
            "--jitter-slow-forgetting" => {
                let value = raw.get(index).ok_or("--jitter-slow-forgetting 缺少值")?;
                index += 1;
                jitter_slow_forgetting = value
                    .parse::<f64>()
                    .map_err(|_| format!("--jitter-slow-forgetting 需要数字：{value}"))?;
            }
            "--jitter-fast-forgetting" => {
                let value = raw.get(index).ok_or("--jitter-fast-forgetting 缺少值")?;
                index += 1;
                jitter_fast_forgetting = value
                    .parse::<f64>()
                    .map_err(|_| format!("--jitter-fast-forgetting 需要数字：{value}"))?;
            }
            "--jitter-hist-min" => {
                let value = raw.get(index).ok_or("--jitter-hist-min 缺少值")?;
                index += 1;
                jitter_hist_min = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-hist-min 需要整数：{value}"))?;
            }
            "--jitter-warmup-packets" => {
                let value = raw.get(index).ok_or("--jitter-warmup-packets 缺少值")?;
                index += 1;
                jitter_warmup_packets = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-warmup-packets 需要整数：{value}"))?;
            }
            "--jitter-warmup-jump-frames" => {
                let value = raw.get(index).ok_or("--jitter-warmup-jump-frames 缺少值")?;
                index += 1;
                jitter_warmup_jump = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-warmup-jump-frames 需要整数：{value}"))?;
            }
            "--jitter-end-grace-ms" => {
                let value = raw.get(index).ok_or("--jitter-end-grace-ms 缺少值")?;
                index += 1;
                jitter_end_grace_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--jitter-end-grace-ms 需要整数：{value}"))?;
            }
            "--catchup" => catchup.enabled = true,
            "--no-catchup" => catchup.enabled = false,
            "--catchup-headroom-ms" => {
                let value = raw.get(index).ok_or("--catchup-headroom-ms 缺少值")?;
                index += 1;
                catchup.overflow_headroom_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-headroom-ms 需要整数：{value}"))?;
            }
            "--catchup-trigger-ms" => {
                let value = raw.get(index).ok_or("--catchup-trigger-ms 缺少值")?;
                index += 1;
                catchup.trigger_excess_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-trigger-ms 需要整数：{value}"))?;
            }
            "--catchup-stop-ms" => {
                let value = raw.get(index).ok_or("--catchup-stop-ms 缺少值")?;
                index += 1;
                catchup.stop_excess_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-stop-ms 需要整数：{value}"))?;
            }
            "--catchup-cooldown-ms" => {
                let value = raw.get(index).ok_or("--catchup-cooldown-ms 缺少值")?;
                index += 1;
                catchup.cooldown_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-cooldown-ms 需要整数：{value}"))?;
            }
            "--catchup-low-dbfs" => {
                let value = raw.get(index).ok_or("--catchup-low-dbfs 缺少值")?;
                index += 1;
                catchup.low_energy_dbfs = value
                    .parse::<f32>()
                    .map_err(|_| format!("--catchup-low-dbfs 需要数字：{value}"))?;
            }
            "--catchup-emergency" => catchup.emergency_enabled = true,
            "--no-catchup-emergency" => catchup.emergency_enabled = false,
            "--catchup-emergency-excess-ms" => {
                let value = raw
                    .get(index)
                    .ok_or("--catchup-emergency-excess-ms 缺少值")?;
                index += 1;
                catchup.emergency_excess_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-emergency-excess-ms 需要整数：{value}"))?;
            }
            "--catchup-emergency-hold-ms" => {
                let value = raw.get(index).ok_or("--catchup-emergency-hold-ms 缺少值")?;
                index += 1;
                catchup.emergency_hold_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("--catchup-emergency-hold-ms 需要整数：{value}"))?;
            }
            "--no-reconnect" => no_reconnect = true,
            "--allow-insecure" => allow_insecure = true,
            "--confirm-new-servers" => confirm_new_servers = true,
            "--trust-fingerprint" => {
                trust_fingerprint = Some(
                    raw.get(index)
                        .ok_or("--trust-fingerprint 缺少 43 位 SPKI SHA-256 指纹")?
                        .clone(),
                );
                index += 1;
            }
            "--reset-pin" => {
                reset_pin = Some(raw.get(index).ok_or("--reset-pin 缺少服务器 UUID")?.clone());
                index += 1;
            }
            "--fec" => fec_enabled = true,
            "--no-fec" => fec_enabled = false,
            "--fec-loss-percent" => {
                let value = raw.get(index).ok_or("--fec-loss-percent 缺少值")?;
                index += 1;
                fec_loss_perc = value
                    .parse::<u8>()
                    .map_err(|_| format!("--fec-loss-percent 需要 0..=30 的整数：{value}"))?;
            }
            "--reconnect-timeout-ms" => {
                let value = raw.get(index).ok_or("--reconnect-timeout-ms 缺少值")?;
                index += 1;
                reconnect_timeout_ms = value
                    .parse::<u64>()
                    .map_err(|_| format!("--reconnect-timeout-ms 需要整数：{value}"))?;
            }
            "--dump-sent" => {
                dump_sent = Some(
                    raw.get(index)
                        .ok_or("--dump-sent 缺少 WAV 文件路径")?
                        .into(),
                );
                index += 1;
            }
            "--dump-mix" => {
                dump_mix = Some(raw.get(index).ok_or("--dump-mix 缺少 WAV 文件路径")?.into());
                index += 1;
            }
            "--dump-arrivals" => {
                dump_arrivals = Some(
                    raw.get(index)
                        .ok_or("--dump-arrivals 缺少 CSV 文件路径")?
                        .into(),
                );
                index += 1;
            }
            "--help" | "-h" => {
                println!(
                    "用法: call --server HOST[:PORT] --channel <语音频道 id 或名称> --nickname <昵称>\n\
                     \x20      地址支持域名/IP、域名:端口、IP:端口；省略端口时使用默认控制端口；默认 https\n\
                     \x20      [--data-dir DIR] [--seconds N]\n\
                     \x20      [--trust-fingerprint <43 位 SPKI SHA-256 指纹>] [--reset-pin <服务器 UUID>]\n\
                     \x20      [--confirm-new-servers（严格模式：首次连接也询问确认）]\n\
                     \x20      首次连接默认静默记住指纹；指纹/UUID 变化会醒目警告并要求输入 y；自动重连遇变化直接终止\n\
                     \x20      [--allow-insecure（仅回环明文，默认拒绝）]\n\
                     \x20      [--list-devices] [--input-device NAME] [--output-device NAME]\n\
                     \x20      [--ptt] [--no-vad] [--vad-threshold RMS] [--vad-hangover-ms MS] [--ptt-release-ms MS]\n\
                     \x20      [--playback-target-frames 1..5] [--jitter-base-ms N] [--jitter-min-ms N]\n\
                     \x20      [--jitter-adaptive F] [--jitter-smoothing N]\n\
                     \x20      [--jitter-target ewma|hist] [--jitter-quantile F] [--jitter-slow-forgetting F]\n\
                     \x20      [--jitter-fast-forgetting F] [--jitter-hist-min N] [--jitter-warmup-packets N]\n\
                     \x20      [--jitter-warmup-jump-frames N] [--jitter-end-grace-ms MS]\n\
                     \x20      [--catchup|--no-catchup（默认开）] [--catchup-headroom-ms 300] [--catchup-trigger-ms 80]\n\
                     \x20      [--catchup-stop-ms 40] [--catchup-cooldown-ms 200] [--catchup-low-dbfs -40]\n\
                     \x20      [--catchup-emergency|--no-catchup-emergency]\n\
                     \x20      [--no-reconnect] [--reconnect-timeout-ms 60000]\n\
                     \x20      [--fec|--no-fec（默认开）] [--fec-loss-percent 20]\n\
                     \x20      [--dump-sent FILE.wav] [--dump-mix FILE.wav] [--dump-arrivals FILE.csv]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    if !jitter_min_explicit && jitter_base_ms != ycall_voice::jitter::DEFAULT_BASE_DELAY_MS {
        // target >= base: lowering only base while min stays 60 would be a
        // silent no-op, so follow base automatically (plan: min follows base).
        jitter_min_ms = jitter_base_ms;
    }
    let fec = ycall_voice::FecConfig {
        enabled: fec_enabled,
        fixed_loss_perc: fec_loss_perc,
        ..ycall_voice::FecConfig::default()
    };
    fec.validate()
        .map_err(|error| format!("FEC 参数无效：{error}"))?;
    if list_devices {
        return Ok(Args {
            server: String::new(),
            channel: String::new(),
            nickname: String::new(),
            data_dir: data_dir.unwrap_or_else(default_data_dir),
            seconds: 0,
            list_devices: true,
            input_device,
            output_device,
            ptt,
            no_vad,
            vad_threshold,
            vad_hangover_ms,
            ptt_release_ms,
            playback_target_frames,
            jitter_base_ms,
            jitter_min_ms,
            jitter_adaptive,
            jitter_smoothing,
            jitter_target,
            jitter_quantile,
            jitter_slow_forgetting,
            jitter_fast_forgetting,
            jitter_hist_min,
            jitter_warmup_packets,
            jitter_warmup_jump,
            jitter_end_grace_ms,
            catchup,
            dump_sent,
            dump_mix,
            dump_arrivals,
            no_reconnect,
            reconnect_timeout_ms,
            fec,
            allow_insecure,
            trust_fingerprint,
            reset_pin,
            confirm_new_servers,
        });
    }
    if !(1..=5).contains(&playback_target_frames) {
        return Err(format!(
            "--playback-target-frames 需在 1..=5 之间（播放环容量 6 帧，默认 3）：{playback_target_frames}"
        ));
    }
    ycall_voice::jitter::JitterConfig {
        base_delay_ms: jitter_base_ms,
        min_delay_ms: jitter_min_ms,
        adaptive_factor: jitter_adaptive,
        jitter_smoothing,
        target_mode: jitter_target,
        histogram_quantile: jitter_quantile,
        histogram_slow_forgetting: jitter_slow_forgetting,
        histogram_fast_forgetting: jitter_fast_forgetting,
        histogram_min_packets: jitter_hist_min,
        warmup_packets: jitter_warmup_packets,
        warmup_jump_frames: jitter_warmup_jump,
        end_grace_ms: jitter_end_grace_ms,
        catchup: catchup.clone(),
        ..ycall_voice::jitter::JitterConfig::default()
    }
    .validate()?;
    let dump_paths: [(&str, Option<&std::path::PathBuf>); 3] = [
        ("--dump-sent", dump_sent.as_ref()),
        ("--dump-mix", dump_mix.as_ref()),
        ("--dump-arrivals", dump_arrivals.as_ref()),
    ];
    for (index, (first_name, first_path)) in dump_paths.iter().enumerate() {
        for (second_name, second_path) in &dump_paths[index + 1..] {
            if let (Some(first), Some(second)) = (first_path, second_path)
                && first == second
            {
                return Err(format!("{first_name} 与 {second_name} 不能指向同一个文件"));
            }
        }
    }
    let server = server.ok_or("缺少 --server")?;
    let server = ycall_core::origin(&server)?;
    if trust_fingerprint
        .as_deref()
        .is_some_and(|value| !ycall_core::tls::is_valid_fingerprint(value))
    {
        return Err("--trust-fingerprint 必须是 43 位 base64url SPKI SHA-256 指纹".into());
    }
    if let Some(uuid) = reset_pin.as_deref() {
        ycall_core::tls::validate_server_id(uuid)?;
    }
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
        list_devices: false,
        input_device,
        output_device,
        ptt,
        no_vad,
        vad_threshold,
        vad_hangover_ms,
        ptt_release_ms,
        playback_target_frames,
        jitter_base_ms,
        jitter_min_ms,
        jitter_adaptive,
        jitter_smoothing,
        jitter_target,
        jitter_quantile,
        jitter_slow_forgetting,
        jitter_fast_forgetting,
        jitter_hist_min,
        jitter_warmup_packets,
        jitter_warmup_jump,
        jitter_end_grace_ms,
        catchup,
        dump_sent,
        dump_mix,
        dump_arrivals,
        no_reconnect,
        reconnect_timeout_ms,
        fec,
        allow_insecure,
        trust_fingerprint,
        reset_pin,
        confirm_new_servers,
    })
}

#[cfg(windows)]
async fn wait_status(
    connection: &ycall_core::Connection,
    what: &str,
    timeout: Option<std::time::Duration>,
    predicate: impl Fn(&ycall_core::Status) -> bool,
) -> Result<ycall_core::Status, String> {
    let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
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
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(format!("{what} 超时：{last_message}"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(windows)]
fn console_trust_notice() -> ycall_core::TrustNotice {
    std::sync::Arc::new(|cert: &ycall_core::tls::CertInfo| {
        println!(
            "已记住服务器指纹 {}（服务器 {}）",
            cert.fingerprint, cert.server_id
        );
    })
}

#[cfg(windows)]
fn console_trust_confirm() -> ycall_core::TrustConfirm {
    use std::io::{BufRead, Write};
    std::sync::Arc::new(|prompt: &ycall_core::TrustPrompt| {
        println!();
        let previous = if prompt.previous_fingerprints.is_empty() {
            "（无已保存指纹）".to_owned()
        } else {
            prompt.previous_fingerprints.join("、")
        };
        match prompt.kind {
            ycall_core::TrustPromptKind::ConfirmNewServer => {
                println!("==== 首次连接：确认服务器指纹（严格模式）====");
                println!("服务器 UUID: {}", prompt.server_id);
                println!("证书 SPKI SHA-256 指纹: {}", prompt.fingerprint);
                if !prompt.previous_fingerprints.is_empty() {
                    println!("此前保存的指纹: {previous}");
                }
                println!("请与服务器管理员显示的指纹逐字核对。");
                println!(
                    "原生客户端无密码，本步只需输入 y 确认；确认前不会登录，也不会发送登录信息。"
                );
                println!(
                    "确认后才会重新建立连接并登录。等待确认最长 {} 秒，超时视为取消。",
                    ycall_core::DEFAULT_TRUST_CONFIRM_TIMEOUT.as_secs()
                );
            }
            ycall_core::TrustPromptKind::IdentityChange(kind) => {
                println!(
                    "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"
                );
                match kind {
                    ycall_core::IdentityChangeKind::FingerprintChanged => {
                        println!("⚠ 严重警告：服务器证书指纹已改变！");
                        println!("服务器 UUID: {}", prompt.server_id);
                        println!("旧指纹: {previous}");
                        println!("新指纹: {}", prompt.fingerprint);
                    }
                    ycall_core::IdentityChangeKind::ServerIdChanged => {
                        println!("⚠ 严重警告：服务器 UUID 已改变！");
                        println!(
                            "旧服务器 UUID: {}",
                            prompt.old_server_id.as_deref().unwrap_or("（未知）")
                        );
                        println!("旧指纹: {previous}");
                        println!("新服务器 UUID: {}", prompt.server_id);
                        println!("新指纹: {}", prompt.fingerprint);
                    }
                }
                println!(
                    "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"
                );
                println!("这可能表示服务器更换了证书或更换了服务器，也可能是中间人攻击。");
                println!("请通过可靠渠道与管理员逐字核对以上完整指纹后再决定。");
                println!(
                    "本步需输入 y 明确确认接受新的服务器身份，其他任意输入取消；原生客户端无密码，确认前不会登录，也不会发送登录信息。"
                );
                println!(
                    "等待确认最长 {} 秒，超时视为取消（不修改任何 pin 记录）。",
                    ycall_core::DEFAULT_TRUST_CONFIRM_TIMEOUT.as_secs()
                );
            }
        }
        match prompt.kind {
            ycall_core::TrustPromptKind::ConfirmNewServer => {
                print!("信任并继续？输入 y 确认，其他任意输入取消: ");
            }
            ycall_core::TrustPromptKind::IdentityChange(_) => {
                print!("确认接受新的服务器身份并继续？输入 y 明确确认接受，其他任意输入取消: ");
            }
        }
        std::io::stdout()
            .flush()
            .map_err(|error| error.to_string())?;
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        Ok(line.trim().eq_ignore_ascii_case("y") || line.trim().eq_ignore_ascii_case("yes"))
    })
}

#[cfg(windows)]
async fn run_async() -> Result<(), String> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ycall_core::{
        Bookmark, ChannelKind, Command, Connection, Identity, ReconnectPolicy, Status,
        bookmark_options, platform,
    };
    use ycall_voice::{CallConfig, CallPhase, VoiceCall};

    let args = parse_args()?;
    if args.list_devices {
        print_device_list();
        return Ok(());
    }
    let reconnect_policy = ReconnectPolicy {
        enabled: !args.no_reconnect,
        total_timeout_ms: args.reconnect_timeout_ms,
        ..ReconnectPolicy::default()
    };
    reconnect_policy
        .validate()
        .map_err(|error| format!("重连参数无效：{error}"))?;
    println!("==== Ycall 语音通话（5b CLI，直连语音服务端）====");
    println!("⚠ 请戴耳机：本示例使用麦克风和输出设备，外放可能啸叫/回声。");
    // The cloud launcher tees console output into a log file. Do not persist
    // the server's address (it may be a public IP); show only that it was given.
    println!("服务器: <已输入>");
    if args.allow_insecure && args.server.starts_with("http://") {
        println!("警告：已显式启用 --allow-insecure（仅允许回环明文；非回环会被拒绝）。");
    }
    println!("频道: {}", args.channel);
    println!("昵称: {}", args.nickname);
    println!(
        "重连: {}（控制 Ping {} ms / {} ms 无响应判定；UDP {} s 起提示 / {} s 重建；退避 {}→{} ms ±{}%，总预算 {} ms）",
        if reconnect_policy.enabled {
            "开"
        } else {
            "关"
        },
        reconnect_policy.control_ping_ms,
        reconnect_policy.control_timeout_ms,
        reconnect_policy.media_unstable_ms / 1000,
        reconnect_policy.media_timeout_ms / 1000,
        reconnect_policy.initial_delay_ms,
        reconnect_policy.max_delay_ms,
        reconnect_policy.jitter_percent,
        reconnect_policy.total_timeout_ms,
    );
    if args.fec.enabled {
        println!(
            "FEC: 开（Opus in-band LBRR，固定 packet_loss_perc={}%；目标 {} kbps；1s 平均上限 {} kbps；DTX 关；反馈自适应未启用）",
            args.fec.fixed_loss_perc,
            args.fec.bitrate_bps / 1000,
            args.fec.max_avg_bitrate_bps / 1000,
        );
    } else {
        println!("FEC: 关（--no-fec，28 kbps，无 LBRR；DTX 关）");
    }
    match (&args.input_device, &args.output_device) {
        (Some(input), Some(output)) => {
            println!("设备: 输入 `{input}` / 输出 `{output}`（按名称选择，找不到会回退默认并警告）")
        }
        (Some(input), None) => println!("设备: 输入 `{input}` / 输出 默认"),
        (None, Some(output)) => println!("设备: 输入 默认 / 输出 `{output}`"),
        (None, None) => println!("设备: 输入/输出 均为默认设备（--list-devices 可列出名称）"),
    }
    if args.ptt {
        println!(
            "发送模式: PTT —— 按住空格说话（松开后保持 {} ms 再停发；VAD 不参与）",
            args.ptt_release_ms
        );
    } else if args.no_vad {
        println!("发送模式: 不启用 VAD（持续发送，--no-vad）");
    } else {
        println!(
            "发送模式: VAD —— 帧 RMS ≥ {} i16 才发送，hangover {} ms，预滚 3 帧（--no-vad 关闭）",
            args.vad_threshold, args.vad_hangover_ms
        );
    }
    let default_tuning = args.playback_target_frames == 3
        && args.jitter_base_ms == ycall_voice::jitter::DEFAULT_BASE_DELAY_MS
        && args.jitter_min_ms == ycall_voice::jitter::DEFAULT_MIN_DELAY_MS
        && args.jitter_adaptive == ycall_voice::jitter::DEFAULT_ADAPTIVE_FACTOR
        && args.jitter_smoothing == ycall_voice::jitter::DEFAULT_JITTER_SMOOTHING
        && args.jitter_target == ycall_voice::jitter::DEFAULT_TARGET_MODE
        && args.jitter_quantile == ycall_voice::jitter::DEFAULT_HISTOGRAM_QUANTILE
        && args.jitter_slow_forgetting == ycall_voice::jitter::DEFAULT_HISTOGRAM_SLOW_FORGETTING
        && args.jitter_fast_forgetting == ycall_voice::jitter::DEFAULT_HISTOGRAM_FAST_FORGETTING
        && args.jitter_hist_min == ycall_voice::jitter::DEFAULT_HISTOGRAM_MIN_PACKETS
        && args.jitter_warmup_packets == ycall_voice::jitter::DEFAULT_WARMUP_PACKETS
        && args.jitter_warmup_jump == ycall_voice::jitter::DEFAULT_WARMUP_JUMP_FRAMES
        && args.jitter_end_grace_ms == ycall_voice::jitter::DEFAULT_END_GRACE_MS
        && args.catchup == ycall_voice::jitter::CatchupConfig::default();
    println!(
        "调优参数: 播放环目标水位 {} 帧 | 抖动 base {} ms / min {} ms / adaptive {} / smoothing {} | 目标模式 {:?} quantile {} slow {} fast {} hist_min {} | warmup {} / seq跳变 {} | end_grace {} ms | catchup {}（headroom {} ms / trig {} ms / stop {} ms / cd {} ms / low {:.0} dBFS / em {}）{}",
        args.playback_target_frames,
        args.jitter_base_ms,
        args.jitter_min_ms,
        args.jitter_adaptive,
        args.jitter_smoothing,
        args.jitter_target,
        args.jitter_quantile,
        args.jitter_slow_forgetting,
        args.jitter_fast_forgetting,
        args.jitter_hist_min,
        args.jitter_warmup_packets,
        args.jitter_warmup_jump,
        args.jitter_end_grace_ms,
        if args.catchup.enabled { "on" } else { "off" },
        args.catchup.overflow_headroom_ms,
        args.catchup.trigger_excess_ms,
        args.catchup.stop_excess_ms,
        args.catchup.cooldown_ms,
        args.catchup.low_energy_dbfs,
        if args.catchup.emergency_enabled {
            "on"
        } else {
            "off"
        },
        if default_tuning {
            "（默认）"
        } else {
            "（试验覆盖）"
        }
    );
    if let Some(path) = &args.dump_sent {
        println!(
            "诊断 dump-sent: {}（实际送进 Opus 编码器的 48 kHz mono 帧；预滚含在内，跳过的静音按采集时钟补零）",
            path.display()
        );
    }
    if let Some(path) = &args.dump_mix {
        println!(
            "诊断 dump-mix: {}（混音后交给播放环形缓冲的 48 kHz mono PCM）",
            path.display()
        );
    }
    if let Some(path) = &args.dump_arrivals {
        println!(
            "诊断 dump-arrivals: {}（每次 recv 一行 CSV：arrival_us,seq,ts,epoch,len,slot,payload_b64；在入 recv 队列前记录；含真实语音载荷，请放 _smoke/ 勿提交）",
            path.display()
        );
    }

    std::fs::create_dir_all(&args.data_dir)
        .map_err(|error| format!("无法创建数据目录 {}：{error}", args.data_dir.display()))?;
    if let Some(uuid) = args.reset_pin.as_deref() {
        let report = ycall_core::tls::reset_pin(&args.data_dir, uuid)?;
        println!(
            "已显式重置 pin：UUID {uuid}（证书 pin：{}，来源 pin：{} 条）；下次连接将按首次连接策略处理（默认静默记住，加 --confirm-new-servers 时询问）。",
            if report.cert_removed {
                "已删除"
            } else {
                "无"
            },
            report.origins_removed
        );
    }
    let identity = Identity::load(&args.data_dir, platform())?;
    println!("身份 UID: {}", identity.uid);

    let bookmark = Bookmark {
        address: args.server.clone(),
        nickname: args.nickname.clone(),
        default_channel: args.channel.clone(),
        ..Bookmark::default()
    };
    let mut options = bookmark_options(&bookmark, platform())?;
    options.allow_insecure = args.allow_insecure;
    options.trust_fingerprint = args.trust_fingerprint.clone();
    options.confirm_new_servers = args.confirm_new_servers;
    options.trust_confirm = Some(console_trust_confirm());
    options.trust_notice = Some(console_trust_notice());
    let connection = Arc::new(Connection::start_with_policy(
        args.data_dir.clone(),
        options,
        platform(),
        reconnect_policy,
    )?);

    let welcome = wait_status(
        &connection,
        "连接服务器",
        // Core owns the connect/handshake budgets and the separate 120 s
        // confirmation window. An outer 15 s wait would cut that window short.
        None,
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
            Some(Duration::from_secs(15)),
            |status: &Status| status.channel_id() == target.id,
        )
        .await?;
    }

    // Ask the server for the native voice endpoint; VoiceCall observes the
    // resulting Connection `voice_endpoint` event and takes over from there.
    connection.send(Command::Voice {
        request: "call".into(),
    })?;

    let vad = ycall_voice::VadConfig {
        enabled: !args.no_vad,
        rms_threshold: args.vad_threshold,
        hangover_frames: args.vad_hangover_ms.div_ceil(20),
        ..ycall_voice::VadConfig::default()
    };
    let jitter_config = ycall_voice::JitterConfig {
        base_delay_ms: args.jitter_base_ms,
        min_delay_ms: args.jitter_min_ms,
        adaptive_factor: args.jitter_adaptive,
        jitter_smoothing: args.jitter_smoothing,
        target_mode: args.jitter_target,
        histogram_quantile: args.jitter_quantile,
        histogram_slow_forgetting: args.jitter_slow_forgetting,
        histogram_fast_forgetting: args.jitter_fast_forgetting,
        histogram_min_packets: args.jitter_hist_min,
        warmup_packets: args.jitter_warmup_packets,
        warmup_jump_frames: args.jitter_warmup_jump,
        end_grace_ms: args.jitter_end_grace_ms,
        catchup: args.catchup.clone(),
        ..ycall_voice::JitterConfig::default()
    };
    let mut call_config = CallConfig {
        vad,
        ptt_mode: args.ptt,
        ptt_release_delay_ms: args.ptt_release_ms,
        dump_sent: args.dump_sent.clone(),
        dump_mix: args.dump_mix.clone(),
        dump_arrivals: args.dump_arrivals.clone(),
        reconnect: reconnect_policy,
        fec: args.fec.clone(),
        ..CallConfig::default()
    };
    call_config.mixer.jitter = jitter_config;
    let audio_config = ycall_audio::AudioConfig {
        input_device: args.input_device.clone(),
        output_device: args.output_device.clone(),
        target_level_frames: args.playback_target_frames,
        ..ycall_audio::AudioConfig::default()
    };
    let device_notes: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let notes_for_open = device_notes.clone();
    let call = VoiceCall::start(connection.clone(), identity, call_config, move || {
        let io = ycall_audio::AudioIo::start(audio_config)?;
        if let Ok(mut notes) = notes_for_open.lock() {
            if let Some(info) = io.input_info() {
                notes.push(format!("输入设备: {}", info.name));
            }
            if let Some(info) = io.output_info() {
                notes.push(format!("输出设备: {}", info.name));
            }
            if let Some(warning) = io.input_device_warning() {
                notes.push(format!("⚠ {warning}"));
            }
            if let Some(warning) = io.output_device_warning() {
                notes.push(format!("⚠ {warning}"));
            }
        }
        Ok(io)
    })?;
    let live_result = call.wait_live(Duration::from_secs(20));
    if let Ok(mut notes) = device_notes.lock() {
        for line in notes.drain(..) {
            println!("{line}");
        }
    }
    live_result?;
    println!("通话已接通（Live），开始每秒统计…");

    let live_start = Instant::now();
    let mut last_report = Instant::now();
    let mut previous = call.stats();
    let mut exit_error: Option<String> = None;
    let mut last_space = false;
    let mut ptt_tick = tokio::time::interval(Duration::from_millis(15));
    ptt_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let mut force_stop = false;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("收到 Ctrl+C，正在停止…");
                break;
            }
            _ = ptt_tick.tick() => {}
        }
        if args.ptt {
            let pressed = space_down();
            if pressed != last_space {
                last_space = pressed;
                call.set_ptt(pressed);
                if pressed {
                    println!("PTT: 按下（开始发送）");
                } else {
                    println!("PTT: 松开（保持 {} ms 后停发）", args.ptt_release_ms);
                }
            }
        }
        if last_report.elapsed() >= Duration::from_millis(900) {
            let current = call.stats();
            let elapsed = live_start.elapsed().as_secs_f64();
            print_stats(
                elapsed,
                last_report.elapsed().as_secs_f64(),
                &previous,
                &current,
                args.dump_sent.is_some() || args.dump_mix.is_some() || args.dump_arrivals.is_some(),
            );
            if current.phase != CallPhase::Reconnecting {
                print_latency(&current);
            }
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
    if final_stats.reconnect_attempts
        + final_stats.reconnect_successes
        + final_stats.reconnect_giveups
        > 0
    {
        println!(
            "重连汇总: 尝试 {} / 成功 {} / 放弃 {} / 媒体重建 {} 次 / 中断累计 {:.1} s / 重连期间跳过采集 {} 帧",
            final_stats.reconnect_attempts,
            final_stats.reconnect_successes,
            final_stats.reconnect_giveups,
            final_stats.media_rehandshakes,
            final_stats.reconnect_total_ms as f64 / 1000.0,
            final_stats.reconnect_skipped_frames,
        );
    }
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
                "通话结束：发送 {} 帧，接收 {} 帧；丢包 late {} / overflow {} / duplicates {}；PLC 段中 {} / 段尾 {}（总 {}），FEC 恢复 {} / 尝试 {} / 失败 {}；追赶 激活 {} / 低能量丢帧 {} / 兜底 {} 次（丢 {} 帧）；underrun {}；stream_errors {}（Xrun {} / DeviceChanged {} / 其他 {}）",
                final_stats.sent_frames,
                final_stats.recv_frames,
                final_stats.mixer_totals.late,
                final_stats.mixer_totals.overflow_dropped,
                final_stats.mixer_totals.duplicates,
                final_stats.mixer_totals.plc_mid_frames,
                final_stats.mixer_totals.plc_tail_frames,
                final_stats.mixer_totals.plc_frames,
                final_stats.mixer_totals.fec_recovered,
                final_stats.mixer_totals.fec_attempted,
                final_stats.mixer_totals.fec_failed,
                final_stats.mixer_totals.catchup_activations,
                final_stats.mixer_totals.catchup_dropped_frames,
                final_stats.mixer_totals.catchup_emergency_events,
                final_stats.mixer_totals.catchup_emergency_dropped_frames,
                final_stats.underruns,
                final_stats.stream_errors,
                final_stats.stream_errors_xrun,
                final_stats.stream_errors_device_changed,
                final_stats.stream_errors_other,
            );
            if args.dump_sent.is_some() || args.dump_mix.is_some() || args.dump_arrivals.is_some() {
                println!(
                    "诊断 dump: sent {} 帧（丢弃 {}）/ mix {} 帧（丢弃 {}）/ arrivals {} 行（丢弃 {}、错误 {}）/ 错误 {}；文件: dump-sent={} dump-mix={} dump-arrivals={}",
                    final_stats.dump_sent_frames,
                    final_stats.dump_sent_dropped,
                    final_stats.dump_mix_frames,
                    final_stats.dump_mix_dropped,
                    final_stats.dump_arrivals_frames,
                    final_stats.dump_arrivals_dropped,
                    final_stats.dump_arrivals_errors,
                    final_stats.dump_errors,
                    args.dump_sent
                        .as_ref()
                        .map_or_else(|| "—".to_owned(), |path| path.display().to_string()),
                    args.dump_mix
                        .as_ref()
                        .map_or_else(|| "—".to_owned(), |path| path.display().to_string()),
                    args.dump_arrivals
                        .as_ref()
                        .map_or_else(|| "—".to_owned(), |path| path.display().to_string()),
                );
            }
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
    dump_enabled: bool,
) {
    let sent_delta = current.sent_frames.saturating_sub(previous.sent_frames);
    let recv_delta = current.recv_frames.saturating_sub(previous.recv_frames);
    let sent_rate = sent_delta as f64 / delta_seconds.max(0.001);
    let recv_rate = recv_delta as f64 / delta_seconds.max(0.001);
    let fec_delta = current
        .mixer_totals
        .fec_recovered
        .saturating_sub(previous.mixer_totals.fec_recovered);
    let fec_attempted_delta = current
        .mixer_totals
        .fec_attempted
        .saturating_sub(previous.mixer_totals.fec_attempted);
    let fec_failed = current.mixer_totals.fec_failed;
    let payload_kbps = current.encoded_payload_bps as f64 / 1000.0;
    let target = match current.jitter_target_delay_ms {
        Some(ms) => format!("{ms} ms"),
        None => "—".to_owned(),
    };
    let rms_db = dbfs(current.current_input_rms);
    let max_rms_db = dbfs(current.max_input_rms_1s);
    let gate_mode = if current.ptt_mode {
        format!(
            "PTT（按下={}）",
            if current.ptt_pressed { "是" } else { "否" }
        )
    } else {
        "VAD".to_owned()
    };
    if current.phase == ycall_voice::CallPhase::Reconnecting {
        let info = current.reconnect.as_ref();
        let attempt = info.map_or(0, |value| value.attempt);
        let elapsed_s = info.map_or(0, |value| value.elapsed_ms) as f64 / 1000.0;
        let next = match info.map(|value| value.next_delay_ms) {
            Some(ms) if ms > 0 => format!("；下次重试 {:.1} s 后", ms as f64 / 1000.0),
            _ => String::new(),
        };
        let reason = info.map_or("控制连接或 UDP 中断", |value| value.reason.as_str());
        println!(
            "[{:6.1}s] Reconnecting | 重连中（第 {} 次，已 {:.1} s）{} | 发送 0/s | 接收 0/s | 缓冲 {} 包 | 当前目标 {} | RTT — | 连接不稳（{:.1}s 无下行）| 重连累计: 尝试 {} / 成功 {} / 放弃 {} | 原因 {}",
            elapsed,
            attempt,
            elapsed_s,
            next,
            current.jitter_buffered_packets,
            target,
            current.downlink_silence_ms as f64 / 1000.0,
            current.reconnect_attempts,
            current.reconnect_successes,
            current.reconnect_giveups,
            reason,
        );
        return;
    }
    let unstable_suffix = if current.downlink_silence_ms >= 3_000 {
        format!(
            " | 连接不稳（{:.1}s 无下行）",
            current.downlink_silence_ms as f64 / 1000.0
        )
    } else {
        String::new()
    };
    let reconnect_suffix =
        if current.reconnect_attempts + current.reconnect_successes + current.reconnect_giveups > 0
        {
            format!(
                " | 重连 尝试 {} / 成功 {} / 放弃 {}（累计中断 {:.1} s）",
                current.reconnect_attempts,
                current.reconnect_successes,
                current.reconnect_giveups,
                current.reconnect_total_ms as f64 / 1000.0,
            )
        } else {
            String::new()
        };
    let dump_suffix = if dump_enabled {
        format!(
            " | dump sent {} 帧（丢 {}）/ mix {} 帧（丢 {}）/ arrivals {} 行（丢 {}、错 {}）/ 错误 {}",
            current.dump_sent_frames,
            current.dump_sent_dropped,
            current.dump_mix_frames,
            current.dump_mix_dropped,
            current.dump_arrivals_frames,
            current.dump_arrivals_dropped,
            current.dump_arrivals_errors,
            current.dump_errors,
        )
    } else {
        String::new()
    };
    let rtt_summary = match &current.rtt {
        Some(rtt) if rtt.is_fresh() => format!(
            "RTT 中位 {:.1} ms（age {:.1} s，last {:.1} ms，n={}，fresh）",
            rtt.median_ms,
            rtt.age_ms as f64 / 1000.0,
            rtt.last_ms,
            rtt.samples
        ),
        Some(rtt) => format!(
            "RTT —（样本过期 {:.1} s，last {:.1} ms，n={}，stale）",
            rtt.age_ms as f64 / 1000.0,
            rtt.last_ms,
            rtt.samples
        ),
        None => "RTT —（无样本）".to_owned(),
    };
    println!(
        "[{:6.1}s] {} | 发送 {:.0}/s（累计 {}）| 接收 {:.0}/s（累计 {}，队列丢弃 {}）| 丢包: late {} / overflow {} / dup {} | PLC 中 {} / 尾 {}（总 {}）/ FEC 恢复 {}/s（累计 {}，尝试 {}/s，失败 {}）| Opus payload 1s {:.1} kbps | silence {} | 抖动目标 {}，缓冲 {} 包（最大 {}，单 speaker 最大 {}）| 水位 {:.2} 帧（min {:.2} / max {:.2}）| underrun {} | capture 丢帧 {} | 错误 send {} / encode {} / recv {} | stream_errors {}（Xrun {} / DeviceChanged {} / 其他 {}）| mute={} deafen={} | 输入RMS 当前 {}（{} dBFS）/ 最近1s最大 {}（{} dBFS）| 门控 {} | VAD跳过 {} / PTT松开 {} / 预滚补发 {}{} | {} | 追赶 激活 {} / 低能量丢帧 {} / 兜底 {} 次（{} 帧）{}{}",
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
        current.mixer_totals.plc_mid_frames,
        current.mixer_totals.plc_tail_frames,
        current.mixer_totals.plc_frames,
        fec_delta,
        current.mixer_totals.fec_recovered,
        fec_attempted_delta,
        fec_failed,
        payload_kbps,
        current.mixer_totals.silence_ticks,
        target,
        current.jitter_buffered_packets,
        current.jitter_buffered_packets_max,
        current.jitter_buffered_packets_max_speaker,
        current.ring_level_frames,
        current.ring_level_min_frames,
        current.ring_level_max_frames,
        current.underruns,
        current.capture_dropped_frames,
        current.send_errors,
        current.encode_errors,
        current.recv_errors,
        current.stream_errors,
        current.stream_errors_xrun,
        current.stream_errors_device_changed,
        current.stream_errors_other,
        current.muted,
        current.deafened,
        current.current_input_rms,
        rms_db,
        current.max_input_rms_1s,
        max_rms_db,
        gate_mode,
        current.vad_suppressed_frames,
        current.ptt_released_frames,
        current.pre_roll_flushed_frames,
        dump_suffix,
        rtt_summary,
        current.mixer_totals.catchup_activations,
        current.mixer_totals.catchup_dropped_frames,
        current.mixer_totals.catchup_emergency_events,
        current.mixer_totals.catchup_emergency_dropped_frames,
        unstable_suffix,
        reconnect_suffix,
    );
}

#[cfg(windows)]
fn print_latency(current: &ycall_voice::CallStats) {
    let rtt = match &current.rtt {
        Some(rtt) if rtt.is_fresh() => format!(
            "{:.1} ms（中位，last {:.1} / min {:.1} / n={} / age {:.1} s）",
            rtt.median_ms,
            rtt.last_ms,
            rtt.min_ms,
            rtt.samples,
            rtt.age_ms as f64 / 1000.0
        ),
        Some(rtt) => format!(
            "—（过期 {:.1} s；last {:.1} / n={}）",
            rtt.age_ms as f64 / 1000.0,
            rtt.last_ms,
            rtt.samples
        ),
        None => "—".to_owned(),
    };
    match &current.latency {
        Some(lat) => println!(
            "延迟估算: 端到端 ≈ {:.1} ms = {:.1}(采集帧) + {:.1}(采集回调) + {:.1}(采集重采样) + {:.1}(网络：本端到服务器 RTT/2) + {}(抖动目标) + {:.1}(播放水位) + {:.1}(输出回调) + {:.1}(输出重采样) | RTT {}",
            lat.total_ms,
            lat.capture_frame_ms,
            lat.capture_callback_ms,
            lat.capture_resample_ms,
            lat.network_one_way_ms,
            lat.jitter_target_ms,
            lat.playback_ring_ms,
            lat.output_callback_ms,
            lat.output_resample_ms,
            rtt,
        ),
        None => {
            let why = match &current.rtt {
                Some(rtt) if !rtt.is_fresh() => format!(
                    "RTT 样本过期 {:.1} s，不用于估算",
                    rtt.age_ms as f64 / 1000.0
                ),
                _ => "尚无远端音频或 RTT 样本".to_owned(),
            };
            println!("延迟估算: 端到端 —（{}）| RTT {}", why, rtt)
        }
    }
}

#[cfg(windows)]
fn dbfs(rms: u16) -> String {
    if rms == 0 {
        "−∞".to_owned()
    } else {
        format!("{:.1}", 20.0 * (f64::from(rms) / 32768.0).log10())
    }
}

#[cfg(windows)]
fn print_device_list() {
    let list = ycall_audio::list_devices();
    println!("输入设备（{}）:", list.inputs.len());
    if list.inputs.is_empty() {
        println!("  （无）");
    }
    for (index, name) in list.inputs.iter().enumerate() {
        println!("  [{index}] {name}");
    }
    println!("输出设备（{}）:", list.outputs.len());
    if list.outputs.is_empty() {
        println!("  （无）");
    }
    for (index, name) in list.outputs.iter().enumerate() {
        println!("  [{index}] {name}");
    }
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

/// `true` while the space bar is held (VK_SPACE = 0x20; GetAsyncKeyState's
/// high bit is the "currently down" state). Used by `--ptt`.
#[cfg(windows)]
fn space_down() -> bool {
    unsafe { (GetAsyncKeyState(0x20) as u16 & 0x8000) != 0 }
}

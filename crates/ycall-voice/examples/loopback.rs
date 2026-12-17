//! File loopback over a real feat/voice-v2 Server: synthesize (or read a WAV)
//! a test signal, encode it with Opus, send it from client A through the
//! Server, decode what client B receives, write a WAV and print a report.
//!
//! Run (with a Server listening on 127.0.0.1:3040 that has a voice channel):
//!   cargo run -p ycall-voice --example loopback -- --server http://127.0.0.1:3040 --out loopback.wav
//!   cargo run -p ycall-voice --example loopback -- --server http://127.0.0.1:3040 --wav input.wav --out loopback.wav
//!
//! Only 48 kHz mono 16-bit PCM WAV input is accepted. Identities use a
//! pass-through test KeyProtection, so this works on Linux as well.
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use ycall_core::{
    Bookmark, ChannelKind, Command as CoreCommand, Connection, Identity, KeyProtection, Status,
    bookmark_options,
};
use ycall_voice::{FRAME_SAMPLES, SAMPLE_RATE, VoiceDecoder, VoiceEncoder, VoiceSession};

const SYNTH_FRAMES: usize = 400; // 8 s at 20 ms
const SILENCE_START: usize = 250; // 5.0 s
const SILENCE_END: usize = 300; // 6.0 s

struct PlainProtection;
impl KeyProtection for PlainProtection {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plaintext.to_vec())
    }
    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }
}
static PLAIN_PROTECTION: PlainProtection = PlainProtection;

struct Args {
    server: String,
    out: PathBuf,
    wav: Option<PathBuf>,
}

fn print_usage() {
    println!(
        "用法: loopback [--server http://127.0.0.1:3040] [--out voice-loopback.wav] [--wav input.wav]"
    );
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut server = "http://127.0.0.1:3040".to_owned();
    let mut out = PathBuf::from("voice-loopback.wav");
    let mut wav = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => server = args.next().ok_or("--server 缺少值")?,
            "--out" => out = PathBuf::from(args.next().ok_or("--out 缺少值")?),
            "--wav" => wav = Some(PathBuf::from(args.next().ok_or("--wav 缺少值")?)),
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(Args { server, out, wav })
}

fn read_wav(path: &PathBuf) -> Result<Vec<i16>, String> {
    let mut reader = WavReader::open(path).map_err(|error| format!("无法读取 WAV：{error}"))?;
    let spec = reader.spec();
    if spec.sample_rate != SAMPLE_RATE
        || spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != SampleFormat::Int
    {
        return Err("只支持 48 kHz 单声道 16-bit PCM WAV".into());
    }
    let mut samples = Vec::new();
    for sample in reader.samples::<i16>() {
        samples.push(sample.map_err(|error| format!("WAV 采样读取失败：{error}"))?);
    }
    if samples.is_empty() {
        return Err("WAV 没有采样".into());
    }
    Ok(samples)
}

/// 8 s synthetic signal: frequency sweep, sweep + low-level noise, a pure
/// silence segment, then a downward sweep again.
fn synthetic_signal(frames: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * FRAME_SAMPLES);
    let mut phase = 0.0f64;
    let mut noise_state = 0x1234_5678u32;
    for frame in 0..frames {
        for k in 0..FRAME_SAMPLES {
            let within = (frame * FRAME_SAMPLES + k) as f64;
            let (freq, amp, noise_amp) = match frame {
                0..150 => (
                    220.0 + (900.0 - 220.0) * (within / (150.0 * FRAME_SAMPLES as f64)),
                    12_000.0,
                    0.0,
                ),
                150..250 => (
                    900.0
                        - (900.0 - 400.0)
                            * (((frame - 150) * FRAME_SAMPLES + k) as f64
                                / (100.0 * FRAME_SAMPLES as f64)),
                    8_000.0,
                    250.0,
                ),
                250..300 => (0.0, 0.0, 0.0),
                _ => (
                    400.0
                        + (700.0 - 400.0)
                            * (((frame - 300) * FRAME_SAMPLES + k) as f64
                                / ((frames - 300) as f64 * FRAME_SAMPLES as f64)),
                    10_000.0,
                    0.0,
                ),
            };
            phase += 2.0 * std::f64::consts::PI * freq / f64::from(SAMPLE_RATE);
            let tone = if amp > 0.0 { amp * phase.sin() } else { 0.0 };
            noise_state = noise_state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            let noise = ((noise_state >> 8) as i32 - 8_388_608) as f64 / 8_388_608.0;
            out.push((tone + noise_amp * noise).round() as i16);
        }
    }
    out
}

/// `source[t]` corresponds to `decoded[t + delay]`; positive delay = codec lag.
fn best_delay(source: &[i16], decoded: &[i16], max_delay: isize) -> isize {
    let mut best = (0isize, f64::MIN);
    for delay in -max_delay..=max_delay {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (source.len() as isize)
            .min(decoded.len() as isize - delay)
            .max(0) as usize;
        if end <= start {
            continue;
        }
        let mut sum = 0.0f64;
        for t in start..end {
            sum += f64::from(source[t]) * f64::from(decoded[(t as isize + delay) as usize]);
        }
        if sum > best.1 {
            best = (delay, sum);
        }
    }
    best.0
}

fn snr_db(source: &[i16], decoded: &[i16], delay: isize) -> f64 {
    let start = if delay < 0 { (-delay) as usize } else { 0 };
    let end = (source.len() as isize)
        .min(decoded.len() as isize - delay)
        .max(0) as usize;
    let mut signal = 0.0f64;
    let mut error = 0.0f64;
    for t in start..end {
        let s = f64::from(source[t]);
        let d = f64::from(decoded[(t as isize + delay) as usize]);
        signal += s * s;
        error += (s - d) * (s - d);
    }
    10.0 * (signal / error.max(1e-12)).log10()
}

async fn wait_status(
    connection: &Connection,
    what: &str,
    predicate: impl Fn(&Status) -> bool,
) -> Result<Status, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = String::new();
    loop {
        if let Some(status) = connection.status_since(0) {
            if status.phase == "disconnected" {
                return Err(format!("{what}: 已断开：{}", status.message));
            }
            last = status.message.clone();
            if predicate(&status) {
                return Ok(status);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("等待超时：{what}（{last}）"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn connect_client(
    server: &str,
    directory: PathBuf,
    nickname: &str,
) -> Result<(Connection, Identity), String> {
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let identity = Identity::load(&directory, &PLAIN_PROTECTION)?;
    let bookmark = Bookmark {
        address: server.to_owned(),
        nickname: nickname.into(),
        ..Default::default()
    };
    let options = bookmark_options(&bookmark, &PLAIN_PROTECTION)?;
    let connection = Connection::start_with(directory, options, &PLAIN_PROTECTION)?;
    wait_status(&connection, "登录", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await?;
    Ok((connection, identity))
}

async fn join_voice_channel(connection: &Connection) -> Result<String, String> {
    let welcome = wait_status(connection, "连接", |status| status.snapshot.is_some()).await?;
    let channel = welcome
        .snapshot
        .as_ref()
        .expect("snapshot checked above")
        .channels
        .iter()
        .find(|channel| channel.kind == ChannelKind::Voice)
        .ok_or("服务器没有语音频道")?
        .id
        .clone();
    if welcome.channel_id() != channel {
        connection.send(CoreCommand::Join {
            channel: channel.clone(),
            password: String::new(),
        })?;
    }
    wait_status(connection, "加入语音频道", |status| {
        status.channel_id() == channel
    })
    .await?;
    Ok(channel)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), String> {
    let args = parse_args()?;
    let (source, source_desc) = match &args.wav {
        Some(path) => {
            let mut samples = read_wav(path)?;
            let remainder = samples.len() % FRAME_SAMPLES;
            if remainder != 0 {
                samples.extend(std::iter::repeat_n(0i16, FRAME_SAMPLES - remainder));
            }
            (samples, format!("WAV {}", path.display()))
        }
        None => (
            synthetic_signal(SYNTH_FRAMES),
            format!(
                "程序内合成信号（扫频 + 低幅噪声 + 静音，{:.2} 秒）",
                SYNTH_FRAMES as f64 * 0.02
            ),
        ),
    };
    let frames = source.len() / FRAME_SAMPLES;

    let mut encoder = VoiceEncoder::new()?;
    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(frames);
    for chunk in source.chunks_exact(FRAME_SAMPLES) {
        encoded.push(encoder.encode(chunk.try_into().expect("chunk size"))?);
    }

    let base = std::env::temp_dir().join(format!(
        "ycall-loopback-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos()
    ));
    let (connection_a, identity_a) =
        connect_client(&args.server, base.join("a"), "loopback-a").await?;
    let (connection_b, identity_b) =
        connect_client(&args.server, base.join("b"), "loopback-b").await?;
    join_voice_channel(&connection_a).await?;
    join_voice_channel(&connection_b).await?;

    connection_a.send(CoreCommand::Voice {
        request: "loopback-a".into(),
    })?;
    connection_b.send(CoreCommand::Voice {
        request: "loopback-b".into(),
    })?;
    let endpoint_a = wait_status(&connection_a, "语音端点 A", |status| {
        status.voice_endpoint.is_some()
    })
    .await?
    .voice_endpoint
    .expect("checked above");
    let endpoint_b = wait_status(&connection_b, "语音端点 B", |status| {
        status.voice_endpoint.is_some()
    })
    .await?
    .voice_endpoint
    .expect("checked above");
    let server_id_a = wait_status(&connection_a, "服务器 ID", |status| {
        !status.server_id.is_empty()
    })
    .await?
    .server_id;
    let server_id_b = wait_status(&connection_b, "服务器 ID", |status| {
        !status.server_id.is_empty()
    })
    .await?
    .server_id;

    let session_a = VoiceSession::connect(&endpoint_a, &identity_a, &server_id_a).await?;
    let session_b = VoiceSession::connect(&endpoint_b, &identity_b, &server_id_b).await?;
    connection_a.send(CoreCommand::Controls {
        request: "loopback-ctl-a".into(),
        send: true,
        receive: true,
    })?;
    connection_b.send(CoreCommand::Controls {
        request: "loopback-ctl-b".into(),
        send: true,
        receive: true,
    })?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let sender_packets = encoded.clone();
    let sender = tokio::spawn(async move {
        // Absolute 20 ms schedule: a drifted sleep would otherwise accumulate
        // and turn 8 s of audio into >12 s on machines with a coarse timer.
        let mut next = tokio::time::Instant::now();
        for (index, packet) in sender_packets.iter().enumerate() {
            session_a
                .send_audio(index as u16, index as u32 * FRAME_SAMPLES as u32, packet)
                .await?;
            next += Duration::from_millis(20);
            tokio::time::sleep_until(next).await;
        }
        Ok::<(), String>(())
    });

    let mut received: HashMap<u16, Vec<u8>> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while received.len() < frames {
        if Instant::now() >= deadline {
            let missing: Vec<u16> = (0..frames as u16)
                .filter(|seq| !received.contains_key(seq))
                .collect();
            return Err(format!(
                "等待 B 收到全部帧超时：{} / {frames}；缺失 seq={missing:?}",
                received.len(),
            ));
        }
        match tokio::time::timeout(Duration::from_millis(200), session_b.recv()).await {
            Ok(Ok(frame)) => {
                if (frame.seq as usize) < frames {
                    received.insert(frame.seq, frame.bytes);
                }
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {}
        }
    }
    sender
        .await
        .map_err(|error| format!("发送任务失败：{error}"))??;

    let mut decoder = VoiceDecoder::new()?;
    let mut decoded: Vec<i16> = Vec::with_capacity(frames * FRAME_SAMPLES);
    let mut concealed = 0usize;
    for seq in 0..frames as u16 {
        match received.get(&seq) {
            Some(bytes) => decoded.extend_from_slice(&decoder.decode(Some(bytes))?),
            None => {
                concealed += 1;
                decoded.extend_from_slice(&decoder.decode(None)?);
            }
        }
    }

    let spec = WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(&args.out, spec)
        .map_err(|error| format!("无法创建 WAV {}：{error}", args.out.display()))?;
    for &sample in &decoded {
        writer
            .write_sample(sample)
            .map_err(|error| format!("写入 WAV 失败：{error}"))?;
    }
    writer
        .finalize()
        .map_err(|error| format!("完成 WAV 失败：{error}"))?;

    let total_payload: usize = encoded.iter().map(Vec::len).sum();
    let average_len = total_payload as f64 / frames as f64;
    let max_len = encoded.iter().map(Vec::len).max().unwrap_or(0);
    let duration = frames as f64 * 20.0 / 1000.0;
    let bitrate_kbps = total_payload as f64 * 8.0 / duration / 1000.0;
    let delay = best_delay(&source, &decoded, 1_500);
    let snr = snr_db(&source, &decoded, delay);

    println!("==== 文件回环报告 ====");
    println!("输入: {source_desc}");
    println!("帧数: {frames}（{} 帧由 PLC 补出）", concealed);
    println!("发出帧数: {frames}；收到帧数: {}", received.len());
    println!("Opus 平均包长: {average_len:.2} 字节；最大: {max_len} 字节");
    println!("平均码率: {bitrate_kbps:.2} kbps（按 20 ms 帧时长计算）");
    println!("下行单包总开销: 56 字节（20 外层头 + 8 nonce + 16 tag + 12 内层头）+ Opus 载荷");
    println!("下行平均包大小: {:.2} 字节", average_len + 56.0);
    println!("对齐延迟: {delay} 采样；对齐后 SNR: {snr:.2} dB（仅用于回归对比，不代表主观音质）");
    if args.wav.is_none() && frames >= SILENCE_END {
        let silence: Vec<usize> = encoded[SILENCE_START..SILENCE_END]
            .iter()
            .map(Vec::len)
            .collect();
        let silence_avg = silence.iter().sum::<usize>() as f64 / silence.len() as f64;
        let silence_max = silence.iter().copied().max().unwrap_or(0);
        println!(
            "静音段: {} 帧（{:.2}–{:.2} 秒），平均包长 {:.2} 字节，最大 {silence_max} 字节，发包 {}/{}（DTX 关闭）",
            silence.len(),
            SILENCE_START as f64 * 0.02,
            SILENCE_END as f64 * 0.02,
            silence_avg,
            silence.len(),
            silence.len()
        );
    }
    println!("输出: {}", args.out.display());
    Ok(())
}

//! File loopback over a real feat/tls-server Server: synthesize (or read a WAV)
//! a test signal, encode it with Opus, send it from client A through the
//! Server, decode what client B receives, write a WAV and print a report.
//!
//! Run (with a Server listening on HOST or HOST:PORT that has a voice channel):
//!   cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --out loopback.wav
//!   cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --wav input.wav --out loopback.wav
//!   cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --loss 0.1 --out loopback.wav
//!
//! `--server` defaults to https and uses the client's default control port when
//! no port is given; first use silently remembers the server
//! certificate SPKI fingerprint unless `--confirm-new-servers` is given.
//! Fingerprint/UUID changes ask with a warning; `--trust-fingerprint <43>`
//! presets first use, and `--allow-insecure` accepts plaintext only for a
//! loopback `http://` server.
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
use ycall_voice::{
    AudioFrame, FRAME_SAMPLES, Mixer, MixerTotals, SAMPLE_RATE, VoiceEncoder, VoiceSession,
};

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
    /// Simulated downlink loss rate, 0.0..=1.0.
    loss: f64,
    allow_insecure: bool,
    trust_fingerprint: Option<String>,
    confirm_new_servers: bool,
}

fn print_usage() {
    println!(
        "用法: loopback --server HOST[:PORT] [--confirm-new-servers] [--allow-insecure（仅回环明文）] [--trust-fingerprint <43位指纹>] [--out voice-loopback.wav] [--wav input.wav] [--loss 0.1]"
    );
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut server: Option<String> = None;
    let mut out = PathBuf::from("voice-loopback.wav");
    let mut wav = None;
    let mut loss = 0.0f64;
    let mut allow_insecure = false;
    let mut trust_fingerprint: Option<String> = None;
    let mut confirm_new_servers = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => server = Some(args.next().ok_or("--server 缺少值")?),
            "--allow-insecure" => allow_insecure = true,
            "--confirm-new-servers" => confirm_new_servers = true,
            "--trust-fingerprint" => {
                trust_fingerprint = Some(args.next().ok_or("--trust-fingerprint 缺少 43 位指纹")?);
            }
            "--out" => out = PathBuf::from(args.next().ok_or("--out 缺少值")?),
            "--wav" => wav = Some(PathBuf::from(args.next().ok_or("--wav 缺少值")?)),
            "--loss" => {
                let value = args.next().ok_or("--loss 缺少值")?;
                loss = value
                    .parse::<f64>()
                    .map_err(|_| format!("--loss 必须是 0 到 1 之间的数字：{value}"))?;
                if !(0.0..=1.0).contains(&loss) {
                    return Err("--loss 必须在 0 到 1 之间".into());
                }
            }
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(Args {
        server: server.ok_or("缺少 --server HOST[:PORT]")?,
        out,
        wav,
        loss,
        allow_insecure,
        trust_fingerprint,
        confirm_new_servers,
    })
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
    // Coarse-to-fine correlation on a 60k-sample window: the jitter buffer adds
    // a 60 ms target delay plus codec look-ahead, and scanning every lag over
    // the whole 8 s stream would be too slow in debug builds.
    let window = source.len().min(decoded.len()).min(60_000);
    let score = |delay: isize, stride: usize| -> f64 {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (source.len() as isize)
            .min(decoded.len() as isize - delay)
            .max(0) as usize;
        let end = end.min(window);
        if end <= start {
            return f64::MIN;
        }
        let mut sum = 0.0f64;
        let mut t = start;
        while t < end {
            sum += f64::from(source[t]) * f64::from(decoded[(t as isize + delay) as usize]);
            t += stride;
        }
        sum
    };
    let mut best = (0isize, f64::MIN);
    let mut delay = -max_delay;
    while delay <= max_delay {
        let value = score(delay, 4);
        if value > best.1 {
            best = (delay, value);
        }
        delay += 8;
    }
    let center = best.0;
    let mut refined = (center, f64::MIN);
    // A chirp's correlation peak is broad; maximize SNR directly in a small
    // window around the coarse lag to land on the true sample alignment.
    for delay in (center - 24)..=(center + 24) {
        let value = snr_db(source, decoded, delay);
        if value > refined.1 {
            refined = (delay, value);
        }
    }
    refined.0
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

/// Deterministic pseudo-random downlink loss mask (`--loss`).
fn loss_mask(frames: usize, rate: f64) -> Vec<bool> {
    let mut state = 0x5EED_1234u64;
    (0..frames)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let uniform = (state >> 33) as f64 / f64::from(1u32 << 31);
            uniform < rate
        })
        .collect()
}

/// Feed one received frame per 20 ms tick through the Mixer (one jitter buffer
/// and decoder per speaker slot), dropping seqs in `mask`. The returned PCM
/// includes the initial target-delay silence and a short flush tail.
fn mix_downlink(
    frames: usize,
    received: &HashMap<u16, AudioFrame>,
    mask: &[bool],
    slots: &[u8],
) -> Result<(Vec<i16>, MixerTotals), String> {
    let base = Instant::now();
    let mut mixer = Mixer::new();
    mixer.set_slots(slots);
    let mut pcm = Vec::new();
    let mut done: Option<(u64, MixerTotals)> = None;
    for step in 0..(frames as u64 + 60) {
        let at = base + Duration::from_millis(step * 20);
        if (step as usize) < frames && !mask[step as usize] {
            let seq = step as u16;
            if let Some(frame) = received.get(&seq) {
                mixer.push(frame.clone(), at);
            }
        }
        pcm.extend_from_slice(&mixer.tick(at));
        if done.is_none() {
            let totals = mixer.totals();
            let produced = totals.played + totals.fec_recovered + totals.plc_frames;
            if produced >= frames as u64 {
                done = Some((step, totals));
            }
        }
        if let Some((stop_step, _)) = done
            && step >= stop_step + 6
        {
            // Keep a few ticks of PCM tail for alignment (codec look-ahead is
            // not a whole frame); stats were frozen when all frames were out.
            break;
        }
    }
    let totals = done
        .map(|(_, totals)| totals)
        .unwrap_or_else(|| mixer.totals());
    Ok((pcm, totals))
}

async fn wait_status(
    connection: &Connection,
    what: &str,
    timeout: Option<Duration>,
    predicate: impl Fn(&Status) -> bool,
) -> Result<Status, String> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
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
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(format!("等待超时：{what}（{last}）"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn console_trust_notice() -> ycall_core::TrustNotice {
    std::sync::Arc::new(|cert: &ycall_core::tls::CertInfo| {
        println!(
            "已记住服务器指纹 {}（服务器 {}）",
            cert.fingerprint, cert.server_id
        );
    })
}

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

async fn connect_client(
    server: &str,
    directory: PathBuf,
    nickname: &str,
    allow_insecure: bool,
    trust_fingerprint: Option<&str>,
    confirm_new_servers: bool,
) -> Result<(Connection, Identity), String> {
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let identity = Identity::load(&directory, &PLAIN_PROTECTION)?;
    let bookmark = Bookmark {
        address: server.to_owned(),
        nickname: nickname.into(),
        ..Default::default()
    };
    let mut options = bookmark_options(&bookmark, &PLAIN_PROTECTION)?;
    options.allow_insecure = allow_insecure;
    options.trust_fingerprint = trust_fingerprint.map(str::to_owned);
    options.confirm_new_servers = confirm_new_servers;
    options.trust_confirm = Some(console_trust_confirm());
    options.trust_notice = Some(console_trust_notice());
    let connection = Connection::start_with(directory, options, &PLAIN_PROTECTION)?;
    wait_status(&connection, "登录", None, |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await?;
    Ok((connection, identity))
}

async fn join_voice_channel(connection: &Connection) -> Result<String, String> {
    let welcome = wait_status(
        connection,
        "连接",
        Some(Duration::from_secs(15)),
        |status| status.snapshot.is_some(),
    )
    .await?;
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
    wait_status(
        connection,
        "加入语音频道",
        Some(Duration::from_secs(15)),
        |status| status.channel_id() == channel,
    )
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
    if args.loss > 0.0 {
        // Without in-band FEC + packet-loss hint the encoder embeds no LBRR and
        // the jitter buffer cannot recover a lost frame from the next packet.
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc((args.loss * 100.0).round() as i32)?;
        encoder.set_voice_signal(true)?;
    }
    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(frames);
    for chunk in source.chunks_exact(FRAME_SAMPLES) {
        encoded.push(encoder.encode(chunk.try_into().expect("chunk size"))?);
    }

    // Baseline for the --loss comparison: same signal/mode/bitrate, FEC off.
    let plain_encoded: Option<Vec<Vec<u8>>> = if args.loss > 0.0 {
        let mut plain_encoder = VoiceEncoder::new()?;
        plain_encoder.set_voice_signal(true)?;
        let mut packets = Vec::with_capacity(frames);
        for chunk in source.chunks_exact(FRAME_SAMPLES) {
            packets.push(plain_encoder.encode(chunk.try_into().expect("chunk size"))?);
        }
        Some(packets)
    } else {
        None
    };

    let base = std::env::temp_dir().join(format!(
        "ycall-loopback-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos()
    ));
    let (connection_a, identity_a) = connect_client(
        &args.server,
        base.join("a"),
        "loopback-a",
        args.allow_insecure,
        args.trust_fingerprint.as_deref(),
        args.confirm_new_servers,
    )
    .await?;
    let (connection_b, identity_b) = connect_client(
        &args.server,
        base.join("b"),
        "loopback-b",
        args.allow_insecure,
        args.trust_fingerprint.as_deref(),
        args.confirm_new_servers,
    )
    .await?;
    join_voice_channel(&connection_a).await?;
    join_voice_channel(&connection_b).await?;

    connection_a.send(CoreCommand::Voice {
        request: "loopback-a".into(),
    })?;
    connection_b.send(CoreCommand::Voice {
        request: "loopback-b".into(),
    })?;
    let endpoint_a = wait_status(
        &connection_a,
        "语音端点 A",
        Some(Duration::from_secs(15)),
        |status| status.voice_endpoint.is_some(),
    )
    .await?
    .voice_endpoint
    .expect("checked above");
    let endpoint_b = wait_status(
        &connection_b,
        "语音端点 B",
        Some(Duration::from_secs(15)),
        |status| status.voice_endpoint.is_some(),
    )
    .await?
    .voice_endpoint
    .expect("checked above");
    let server_id_a = wait_status(
        &connection_a,
        "服务器 ID",
        Some(Duration::from_secs(15)),
        |status| !status.server_id.is_empty(),
    )
    .await?
    .server_id;
    let server_id_b = wait_status(
        &connection_b,
        "服务器 ID",
        Some(Duration::from_secs(15)),
        |status| !status.server_id.is_empty(),
    )
    .await?
    .server_id;
    let members_b = wait_status(
        &connection_b,
        "成员列表",
        Some(Duration::from_secs(15)),
        |status| status.snapshot.is_some(),
    )
    .await?;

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

    let mut received: HashMap<u16, AudioFrame> = HashMap::new();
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
                    received.insert(frame.seq, frame);
                }
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {}
        }
    }
    sender
        .await
        .map_err(|error| format!("发送任务失败：{error}"))??;

    let mut mask = vec![false; frames];
    let mut dropped = 0usize;
    if args.loss > 0.0 {
        mask = loss_mask(frames, args.loss);
        dropped = mask.iter().filter(|&&dropped| dropped).count();
    }

    // The Snapshot maps slots to UIDs; also accept any slot seen on the wire.
    let mut slots: Vec<u8> = members_b
        .snapshot
        .as_ref()
        .map(|snapshot| {
            snapshot
                .members
                .iter()
                .map(|member| member.slot as u8)
                .collect()
        })
        .unwrap_or_default();
    for frame in received.values() {
        if !slots.contains(&frame.slot) {
            slots.push(frame.slot);
        }
    }
    slots.sort_unstable();
    slots.dedup();

    let (mixed, main_totals) = mix_downlink(frames, &received, &mask, &slots)?;
    let delay = best_delay(&source, &mixed, 6_000);
    if delay < 0 || delay as usize + source.len() > mixed.len() {
        return Err(format!(
            "对齐后采样不足：delay={delay}，解码 {} 采样，需要 {}",
            mixed.len(),
            source.len()
        ));
    }
    let aligned = &mixed[delay as usize..delay as usize + source.len()];
    let snr = snr_db(&source, &mixed, delay);

    let spec = WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(&args.out, spec)
        .map_err(|error| format!("无法创建 WAV {}：{error}", args.out.display()))?;
    for &sample in aligned {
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

    let comparison = if let Some(plain) = &plain_encoded {
        // Same loss mask and same slots through the same mixer pipeline, but
        // with FEC-off packets; both encoders' bitrates are reported together
        // with their SNRs so the comparison is fair.
        let mut plain_received: HashMap<u16, AudioFrame> = HashMap::new();
        for (index, packet) in plain.iter().enumerate() {
            if let Some(base_frame) = received.get(&(index as u16)) {
                plain_received.insert(
                    index as u16,
                    AudioFrame {
                        slot: base_frame.slot,
                        priority: base_frame.priority,
                        epoch: base_frame.epoch,
                        seq: index as u16,
                        ts: base_frame.ts,
                        bytes: packet.clone(),
                    },
                );
            }
        }
        let (plain_mixed, plain_totals) = mix_downlink(frames, &plain_received, &mask, &slots)?;
        let plain_delay = best_delay(&source, &plain_mixed, 6_000);
        let plain_snr = snr_db(&source, &plain_mixed, plain_delay);
        let plain_bytes: usize = plain.iter().map(Vec::len).sum();
        let plain_kbps = plain_bytes as f64 * 8.0 / duration / 1000.0;
        Some((plain_snr, plain_kbps, plain_totals))
    } else {
        None
    };

    println!("==== 文件回环报告 ====");
    println!("输入: {source_desc}");
    println!("帧数: {frames}");
    println!("发出帧数: {frames}；收到帧数: {}", received.len());
    if args.loss > 0.0 {
        println!(
            "模拟下行丢包: {:.1}%（丢弃 {dropped}/{frames} 帧，固定种子 LCG）",
            args.loss * 100.0
        );
    }
    println!("Opus 平均包长: {average_len:.2} 字节；最大: {max_len} 字节");
    println!("平均码率: {bitrate_kbps:.2} kbps（按 20 ms 帧时长计算）");
    println!("下行单包总开销: 56 字节（20 外层头 + 8 nonce + 16 tag + 12 内层头）+ Opus 载荷");
    println!("下行平均包大小: {:.2} 字节", average_len + 56.0);
    println!(
        "解码统计（抖动缓冲+混音）: Frame {}；FEC 恢复 {}；PLC {}；Silence {}；resync {}",
        main_totals.played,
        main_totals.fec_recovered,
        main_totals.plc_frames,
        main_totals.silence_ticks,
        main_totals.resyncs
    );
    println!("对齐延迟: {delay} 采样；对齐后 SNR: {snr:.2} dB（仅用于回归对比，不代表主观音质）");
    if let Some((plain_snr, plain_kbps, plain_totals)) = &comparison {
        println!("同丢包率对比（相同丢包掩码）：");
        println!(
            "  抖动+FEC: SNR {snr:.2} dB，编码平均码率 {bitrate_kbps:.2} kbps，FEC 恢复 {}，PLC {}，Silence {}",
            main_totals.fec_recovered, main_totals.plc_frames, main_totals.silence_ticks
        );
        println!(
            "  无 FEC:   SNR {plain_snr:.2} dB，编码平均码率 {plain_kbps:.2} kbps，FEC 恢复 {}，PLC {}，Silence {}",
            plain_totals.fec_recovered, plain_totals.plc_frames, plain_totals.silence_ticks
        );
    }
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

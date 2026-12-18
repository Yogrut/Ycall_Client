# Ycall 原生客户端

Windows 桌面客户端，**Rust + GPUI**（`gpui-kit 0.9.1`）。界面与逻辑全部在 Rust 内，不依赖 Qt/QML、C++ 或 .NET。

## 结构

| 文件 | 职责 |
|---|---|
| `src/main.rs` | GPUI 窗口与界面：书签面板、连接/断开、频道栏、文字消息、状态行 |
| `src/connection.rs` | WebSocket 控制通道：连接、快照校验、状态推送、文字消息发送 |
| `src/identity.rs` | 设备身份：P-256 签名密钥，私钥经 Windows DPAPI 加密后保存为 `identity.dpapi` |

## 数据目录

启动时取第一个命令行参数；没有参数时使用 `%LOCALAPPDATA%\Ycall\Desktop`。目录内保存：

- `settings.json`：书签
- `identity.dpapi`：设备私钥（DPAPI 绑定当前 Windows 用户）

## 构建与运行

环境：Windows x64、Rust **1.87+**（edition 2024；`opus-codec 0.2.0` 的最低要求）、
**CMake**（PATH 中可找到）和 **MSVC C 工具链**（VS 2022 C++ Build Tools 的 `cl.exe`）。

`ycall-voice` 使用 `opus-codec 0.2.0`，由 CMake 从 vendored libopus 1.5.2 源码构建静态库。
不需要 libclang/LLVM：crate 自带预生成的 `src/bindings.rs`，请勿删除它；也不要开启
`system-lib`（需要系统 libopus / pkg-config）或 `dred`（不支持 Windows）。CMake 可以
`python -m pip install --user cmake` 装在用户目录，或通过 Visual Studio Installer 勾选
“C++ CMake tools for Windows”。

```powershell
cargo build --release
cargo run --release
cargo run --release -- D:\path\to\data
```

产物为 `target\release\ycall-client.exe`，尚未做发布打包。

## 当前状态

- 已实现：书签增删与保存、连接/断开、频道列表与文字消息、连接状态展示、设备身份加载。
- 未实现：原生 UDP 语音与音频设备（控制通道准入不代表音频就绪）、文件与图片、身份/书签跨设备同步、好友与跨 ID 聊天。

## 语音传输集成测试

`ycall-voice` 的集成测试（`transport` 和 `codec_loopback`）需要真实的 `feat/voice-v2` 服务端，默认 `#[ignore]`，不会随普通 `cargo test` 运行。两个测试都用测试用的直通 `KeyProtection`（不走 Windows DPAPI），Linux 也可以跑。

```powershell
# 在 Ycall_Server 仓库（feat/voice-v2）构建
cargo build -p ycall-server

# 在本仓库
$env:YCALL_SERVER_BIN = "D:\SYStemFiles\文档\Git repository\Ycall-repos\Ycall_Server\target\debug\ycall-server.exe"
cargo test -p ycall-voice --test transport -- --ignored --nocapture
cargo test -p ycall-voice --test codec_loopback -- --ignored --nocapture
```

集成测试用临时数据库和随机端口启动服务端，两个客户端各自用临时身份登录、加入语音频道、完成 UDP 语音握手，然后检查 100 个合成帧的转发以及伪造/重放/超长包被拒后连接仍存活。

`codec_loopback` 检查 Opus 编码 → 真实服务端转发 → 解码后的对齐 SNR（阈值 12.0 dB；实测 15.09 dB，留约 3 dB 余量）。

## Opus 编解码与文件回环

- `ycall_voice::VoiceEncoder`：48 kHz 单声道、20 ms（960 采样）帧、VoIP 应用类型，默认码率 28 kbps，默认关闭 FEC 和 DTX；提供码率、复杂度、FEC、预期丢包百分比、DTX、VBR 的设置方法。
- `ycall_voice::VoiceDecoder`：每个说话者一个实例；`decode(Some(packet))` 正常解码，`decode(None)` 做丢包补偿；`decode_fec(next_packet)` 用下一个包做带内 FEC 恢复。三者都返回 960 采样。
- `ycall_voice::JitterBuffer`：按说话人的抖动缓冲。seq 按 u16 回绕比较；epoch 切换或到达间隔 >500 ms / ts 跳变 >1 s 时视为新的说话段并重新同步（该样本不计入抖动估计）；目标延迟 `clamp(base + 2·EWMA抖动, min, max)`，默认 60 ms、最大 200 ms；缺帧时下一包带 LBRR 就用 `decode_fec`，否则 `decode(None)` PLC；连续丢包超过 5 帧输出 `Silence` 并等待重同步；缓冲上限 500 ms；播放锚点取最近 100 个包 `arrival − seq×20 ms` 的最小值（跟随时钟漂移）。
- `ycall_voice::Mixer`：按 slot 管理多个说话人（每人独立 VoiceDecoder + JitterBuffer），每 20 ms 输出 i32 累加、限幅到 i16 的混音 PCM；未知 slot 先缓存最多 8 帧，`set_slots`（来自 Snapshot.members）后灌入；说话人 5 秒无包回收；epoch 变化时重建该 slot 的解码器。

文件回环示例（先自行启动一个带语音频道的 `feat/voice-v2` 服务端，默认地址 `http://127.0.0.1:3040`）：

```powershell
cargo run -p ycall-voice --example loopback -- --server http://127.0.0.1:3040 --out voice-loopback.wav
# 也可以读 48 kHz 单声道 16-bit PCM WAV：
cargo run -p ycall-voice --example loopback -- --server http://127.0.0.1:3040 --wav input.wav --out voice-loopback.wav
# 模拟 10% 下行丢包（开 FEC，并同时报告无 FEC 基准的 SNR 与编码码率）：
cargo run -p ycall-voice --example loopback -- --server http://127.0.0.1:3040 --loss 0.1 --out voice-loopback.wav
```

示例会合成 8 秒测试信号（扫频 + 低幅噪声 + 1 秒静音），编码后由客户端 A 发给真实服务端、客户端 B 接收后经 `Mixer`（抖动缓冲 + 混音 + 解码）写出 WAV，然后报告发出/收到帧数、平均/最大包长、平均码率、下行单包总开销（56 字节 + Opus 载荷）、解码统计（Frame/FEC/PLC/Silence）、对齐后 SNR 和静音段包长。`--loss` 在接收侧用固定种子随机丢帧模拟下行丢包，并并排给出「抖动+FEC」和「无 FEC」两条路径的 SNR 与编码平均码率。

## 音频设备层（ycall-audio，仅 Windows）

- 使用 cpal 0.18.2（WASAPI 共享模式）打开默认输入/输出设备；内部统一为 48 kHz 单声道 i16、20 ms（960 采样）帧。
- **设备配置选择**（纯逻辑 `config.rs::pick_config`，单测）：① 默认配置采样率已是 48000 Hz → 直接用默认配置（保持系统混音格式，不走自动转换）；② 否则在含 48 kHz 的 supported 配置里按格式优先级 **F32 > I32 > I16** 选（F64/I64/I24 仅在无更好格式时用；I8/U8/U16/U24/U32/U64/未知格式一律不选），同一格式下 mono 优先、再按列表顺序；③ 没有可用的 48 kHz 配置 → 回退默认配置 + **rubato 5.1.1 `Fft`** 重采样。echo 启动时会打印输入/输出各自的默认配置、完整 `supported_*_configs` 列表（声道、采样率范围、格式）和最终选中的配置/格式。
- 采集回调：声道平均 → 采样格式转换 →（必要时）重采样 → **80 Hz 二阶 Butterworth 高通**（直流/次声阻断）→ 960 帧 → 无锁有界队列（容量 10 帧；满了丢最旧的并计数）。编码线程从队列取帧。
- 高通滤波器（`filter.rs`，RBJ 双二阶、Q=1/√2，f64 系数与状态，Direct Form II Transposed）在 `CapturePipeline` 创建时建好，逐样本处理不分配、不加锁；麦克风刚打开时的数秒 DC/次声瞬态（RMS 最高约 0.3）会被压掉，1 kHz 衰减约 0.000 dB。可用 `echo --no-highpass` 关闭做对比。
- 播放：环形缓冲 6 帧、启动预填 3 帧（目标水位）；输出回调从 ring 取样本，空了补零并记一次 `underrun`。`AudioIo::spawn_ticker` 每约 5 ms 醒一次，**只在水位低于目标时才调用 `tick()` 产一帧写入 ring**（水位驱动，不再用固定 20 ms 自走时钟，避免系统定时器与声卡时钟漂移）。
- 音频回调硬规则（代码里有注释）：**不分配内存、不加锁、不解码、不联网**；只用预分配缓冲、原子计数和无锁队列。Opus 编解码在编码线程，`Mixer::tick` 在定时线程。
- 统计 `AudioStats`：捕获帧、采集丢帧、underrun、stream_errors、播放环水位（当前/min/max 帧）、设备名/原生采样率/声道/所走路径、输入/输出 cpal 回调的实际帧数。
- 流错误明细：cpal 错误回调里只写原子（预分配的 16 槽固定日志：`ErrorKind` 编码、输入/输出、毫秒时间、`cpal::Error::message()` 描述文本最多 256 字节），回调外由 `AudioIo::stream_error_events()` 解码；echo 结束时逐条打印“第几秒 / 哪条流 / ErrorKind / 描述文本”。cpal 0.18 用 `ErrorKind` 取代了旧版 `StreamError`（旧 `BackendSpecific` 对应 `BackendError` + `message()`）。
- 回调耗时统计：每个数据回调首尾各 `Instant::now()`，原子记录次数、总耗时、最大耗时、以及耗时超过**该次回调自身缓冲时长一半**（`帧数 / 采样率 / 2`）的次数；`AudioStats.input_callback_timing` / `output_callback_timing`，echo 结束时打印平均/最大 ms 与超半次数。回调内不分配、不加锁。
- 根 `Cargo.toml` 设了 `[profile.dev.package."*"] opt-level = 3`：调试构建里依赖（rubato、opus、cpal 等）也按 O3 编译，自身 crate 仍是 debug；用 release 跑音频测试更接近实际。

### echo 示例（**请戴耳机！** 外放会啸叫）

```powershell
cargo run -p ycall-audio --example echo
cargo run -p ycall-audio --example echo -- --seconds 10
```

采集麦克风 → Opus 编码 → 解码 → 直接写播放环，不走网络；用来验证设备和链路延迟。每秒打印统计和估算延迟（采集帧 + 设备回调缓冲 + ring 目标水位 + 重采样延迟）。`--seconds N` 跑 N 秒后自动退出（默认一直跑到关闭）。**采集时钟和播放时钟来自两个设备，长时间 echo 偶尔 underrun 或丢帧属于时钟漂移，这一步不处理。**

诊断开关（WAV 默认写到当前目录，可用 `--out-dir DIR` 指定目录）：

| 参数 | 输出 | 内容 |
|---|---|---|
| `--dump-raw` | `raw.wav` | 采集回调的原始样本，f32 交错（原生采样率/声道） |
| `--dump-48k` | `capture48k.wav` | 重采样并混成单声道、再过 80 Hz 高通后的 48 kHz 单声道（编码前） |
| `--dump-decoded` | `decoded.wav` | Opus 解码后、进播放环前的 PCM |
| `--tone` | — | 不用麦克风：只开输出流，由水位 ticker 直接向播放路径送 440 Hz 正弦（不能与 `--dump-raw/--dump-48k` 同用） |
| `--no-opus` | — | 旁路编解码：采集 PCM 直接送播放（此时 `decoded.wav` 与 `capture48k.wav` 逐样本相同） |
| `--no-highpass` | — | 关闭采集管线的 80 Hz 直流阻断高通（做滤波前后 A/B 对比；`raw.wav` 始终是滤波前的原始回调样本） |

### 先录后放 / 播放 WAV（不同时录放）

```powershell
# 先只开输入流录 10 秒（期间不开输出流），关掉输入流后再开输出流整段播放
cargo run --release -p ycall-audio --example echo -- --record-play --seconds 10

# 不开麦克风，直接播放 48 kHz 单声道 16-bit WAV（ticker 水位驱动 + 环形缓冲）
cargo run --release -p ycall-audio --example echo -- --play capture48k.wav
```

- `--record-play --seconds N`：第一阶段 `AudioIo::start_capture_only` 只开输入流录 N 秒（N×50 帧；`--dump-48k` 可保存 `capture48k.wav`）；随后 Drop 采集流并等 200 ms 释放设备；第二阶段 `AudioIo::start_playback_only` + `AudioIo::spawn_ticker`（水位驱动）经环形缓冲 + 输出回调把刚录的 PCM 完整播放一遍。全部帧写入 ring 后调用 `begin_playback_drain()`（末尾排空时的短回调只补零、不算 underrun），ring 排空后立刻 `stop_output_stream()`。
- `--play FILE.wav`：不打开输入流，只开输出流；要求 48 kHz / 单声道 / 16-bit PCM WAV，末帧不足 960 采样补零。
- 两个模式结束时都会打印 `播放完成：写入 … 帧，underrun …`、输出回调耗时（平均/最大/超过缓冲一半次数）和 stream_errors。
- `spawn_ticker` 的 `tick` 现在返回 `Option<[i16; 960]>`：`Some` 产帧；`None` 表示内容结束（ticker 线程退出），`--tone` 和实时 Mixer 会一直返回 `Some`。

## 语音通话（VoiceCall，5a）

`ycall_voice::VoiceCall` 把控制连接与语音传输、音频设备接起来（不涉及 GPUI）：

`Connection 的 voice_endpoint 事件 → VoiceSession Noise 握手 → controls{send:true,receive:true} → AudioIo（或 FakeAudio）+ 收发/播放线程`

- **调用分工**：调用方先 `Command::Join` 语音频道 + `Command::Voice{request}`；`VoiceCall::start(connection, identity, config, open_audio)` 从 `Connection` 的 `voice_endpoint` 事件开始（轮询 `status_since` ~50 ms），握手成功后发 `controls`，再打开音频、起 ticker 与收发任务；`wait_live(timeout)` 等 `Live`。
- **发送任务**：按采集队列的节拍（`try_recv_capture`；无帧时 sleep 1 ms）→ `VoiceEncoder` → `send_audio(seq, ts)`。`seq = frame_index as u16`、`ts = frame_index*960`（u16/u32 回绕）；**不另起 20 ms 时钟**（输入设备时钟由采集回调给出，另起定时器会漂移）。mute 时仍取帧并推进时钟，但不 encode、不发包。
- **接收任务**：`session.recv().await` 返回后**立刻 `Instant::now()`**，把 `(AudioFrame, arrival)` 入有界队列（默认 64 帧）；ticker 线程 drain 后把 arrival **原样**传给 `Mixer.push`（不能在 ticker 取时间，否则抖动估计被量化到 ticker 节拍、自适应延迟失效）。`recv` 永远不被队列阻塞：队列满时 `try_send` 失败只丢帧计数，保证 PONG 一直及时读走。
- **播放**：ticker 线程独占 `Mixer`；每次水位 < target 时：drain snapshot slots → `set_slots`，drain 接收队列 → `push`，`Mixer.tick(now)` → `write_frame`。**没有 speaker 也持续 tick 并写全 0 帧**（避免设备 underrun）；deafen 时仍 push/tick，但写全 0 帧。`stop` 时 tick 返回 `None` 结束线程。
- **状态机** `CallState`/`CallPhase`（原子无锁）：`Idle → WaitingEndpoint → Handshaking → Live → Stopped/Failed`；mute/deafen 是原子标志：`audio_send_enabled = Live && !muted`、`audio_play_enabled = Live && !deafened`。
- **有界队列**：采集队列 10（AudioIo）、播放 ring 6/target 3（AudioIo）、接收→ticker 64、snapshot slot 更新 8；音频回调不加锁/不分配，`Mixer` 只在 ticker 线程。
- **`CallAudio` trait** 是最小音频接缝：Windows 下 `impl CallAudio for ycall_audio::AudioIo`；无声卡/集成测试用 `FakeAudio`（20 ms 假 ticker + 内存采集队列/播放帧记录）。
- **`CallStats`**：发送/接收帧、mute 跳过、send/encode/recv 错误、接收队列丢弃、capture 丢弃、`MixerTotals`（late / overflow / duplicates / plc / fec / silence / resync…）、`jitter_target_delay_ms`、**`jitter_buffered_packets`（当前包数）与 `jitter_buffered_packets_max`（历史最大值）**、`underruns`、播放水位（当前/min/max）、`stream_errors` 等。
- **stop**：`controls{send:false, receive:false}`（best effort）→ 停 ticker → drop 音频设备 → 取消收发任务 → drop `VoiceSession`。`ycall_core::Command` 没有 VoiceStop，服务端会话由控制连接断开/超时清理。

示例（Windows 真机，**请戴耳机**）：

```powershell
cargo run --release -p ycall-voice --example call -- --server http://127.0.0.1:3040 --channel 大厅 --nickname alice
# 可选 --data-dir DIR（默认 %LOCALAPPDATA%\Ycall\Desktop）、--seconds N（Live 后跑 N 秒自动退出）；Ctrl+C 干净停止
```

`--channel` 接受语音频道 id 或名称；找不到会列出服务器上的语音频道。每秒统计包含发送/接收帧数与速率、丢包相关计数、抖动目标延迟、抖动缓冲当前/历史最大包数、播放水位、underrun 等。

集成测试（真实服务端 + `FakeAudio`，无需声卡，Linux 也可跑；默认 `#[ignore]`）：

```powershell
$env:YCALL_SERVER_BIN = "...\ycall-server.exe"
cargo test -p ycall-voice --test call -- --ignored --nocapture
```

验证：握手→controls、A→B 音频（slot/Opus 可解码）、B→A 播放、mute 停包但会话与接收/keepalive 仍在、unmute 恢复、deafen 静音帧且 recv/mixer 继续、stop 后无包且 ticker 停止。`transport`/`codec_loopback` 仍保持 ignored。

## 语音通话 5b：VAD 静音停发、PTT、设备选择、流错误

**为什么不用 Opus DTX**：实测现有编码器（160 帧：10–70 帧为 440 Hz 语音，其后 90 帧全静音）：DTX 关闭时静音帧每帧 3 字节（≈50 包/s）；`set_dtx(true)` 后 90 个静音帧仍发 77 个 ≤2 字节包 + 13 个 3 字节包（共 252 B，仍 ≈50 包/s）。DTX 只把包变小、不减少包数，达不到“基本不发语音包”，因此采用发送端**帧 RMS 能量门限 VAD**，不启用 Opus DTX。

- **VAD**（`VadConfig`，默认开启）：每帧 960 样本算 RMS（i16 单位 0..=32767），`rms >= rms_threshold`（默认 **60**，约 −54.7 dBFS）算语音；打开后低于阈值仍继续发 `hangover_frames`=**15** 帧（300 ms），之后停发。`pre_roll_frames`=**3**：发送任务始终缓存最近 3 帧采集帧（各自带 seq/ts），门限打开时先按顺序编码发出这 3 帧，再发当前帧 → 预滚帧 seq/ts 连续（`k-3..=k`），**首个包是低音量的预滚帧**。停发期间 seq/ts 仍按采集帧推进（不重置）；恢复时到达间隔 >500 ms → 接收端 `is_new_speech_segment` 新说话段，<500 ms 由 PLC / resync 处理，两种路径都不会卡死。
- **PTT**：`CallConfig.ptt_mode` 或 `VoiceCall::set_ptt_mode(bool)` 开启；`VoiceCall::set_ptt(bool)` 设按键状态。PTT 模式绕过 VAD（按下即发，含静音帧），松开后继续发 `ptt_release_delay_ms`（默认 **100 ms** = 5 帧）再停；mute 仍优先。`call --ptt` 每 15 ms 轮询空格（`GetAsyncKeyState(VK_SPACE)`）；`--ptt-release-ms N` 可调。`--no-vad` 回到持续发送（诊断用）。
- **设备选择**：`ycall_audio::list_devices() -> DeviceList { inputs, outputs }`；`AudioConfig.input_device / output_device: Option<String>`（默认 None = 默认设备）；按名精确匹配（trim 后），找不到回退默认设备并记录 `AudioIo::input_device_warning() / output_device_warning()`。`call --list-devices`、`--input-device NAME`、`--output-device NAME`；live 后打印实际设备名与回退警告。echo 的所有诊断开关不变。
- **设备拔出 / 流错误**：cpal 流错误经 `CallAudio::stream_error_events() -> Vec<CallStreamError>` 交给 supervisor；`Xrun` / `DeviceChanged` 非致命（只计数；5a 真机每次启动有 1 次输入 Xrun），其余 kind（`DeviceNotAvailable` / `BackendError` / …）→ `CallPhase::Failed` + `last_error`（含“输入流/输出流”、kind、message）。另有**无回调 watchdog**：输入/输出 cpal 回调计数在 `device_stall_timeout`（默认 2 s）内不变 → Failed（例如“音频流出错：输出流 2.0 秒没有回调（设备可能已拔出）”）；**开始后前 `device_stall_grace`（默认 3 s）不判定**。`FakeAudio::simulate_stream_error(stream, kind, message)`、`set_output_stalled(true)` 供测试。
- **RMS 统计**（调 `--vad-threshold` 用）：`CallStats.current_input_rms`（当前帧 RMS，i16）与 `max_input_rms_1s`（最近 1 秒 / 50 帧最大 RMS）；`call` 每秒行打印 `输入RMS 当前 X（… dBFS）/ 最近1s最大 Y（… dBFS）`，并列出 `VAD跳过 / PTT松开 / 预滚补发` 计数与门控模式。`--vad-threshold N`（i16 RMS）、`--vad-hangover-ms N`。
- **新增 `CallStats` 字段**：`vad_suppressed_frames`、`ptt_released_frames`、`pre_roll_flushed_frames`、`current_input_rms`、`max_input_rms_1s`、`input_callbacks`、`output_callbacks`、`ptt_mode`、`ptt_pressed`。
- **默认值**：VAD 阈值 60 / hangover 15 帧 / 预滚 3 帧；PTT 释放延迟 100 ms；watchdog 2 s、宽限 3 s。
- 单测（`crates/ycall-voice/src/call.rs`）：VAD 阈值与 hangover、预滚（首个包为低音量预滚帧、seq `2,3,4,5` 连续；长静音后 `38,39,40,41`）、PTT 释放延迟（100 ms = 5 帧、40 ms = 2 帧、0 = immediate）、PTT 预滚、RMS 滑窗、mute 优先于 PTT、默认值、流错误分类；`ycall-audio::devices` 名称解析。集成测试（ignored，真实服务端 + FakeAudio）新增 VAD 预滚/新说话段、PTT、流错误、输出/输入 watchdog 场景。

## 语音通话 5c：诊断 WAV dump（`--dump-sent` / `--dump-mix`）

`call` 示例新增两个诊断开关（5b 的 `--no-vad` 等开关全部保留）：

- **`--dump-sent FILE.wav`**：把**实际送进 Opus 编码器**的 48 kHz 单声道帧按顺序写成 16-bit PCM WAV（20 ms/帧 = 960 采样，96 KB/s）。含**预滚帧**、VAD hangover 帧、PTT 按下/释放保持帧；被 VAD 或 mute 跳过的帧按采集帧号 `frame_index * 960` **零填充**保持时间对齐（`OutgoingFrame.index` 单调帧号）；结束时补齐到最后采集帧（`capture_frames`）。所以 WAV 第 i 帧对应采集时钟第 i 帧。
- **`--dump-mix FILE.wav`**：把**混音后交给播放环形缓冲**的 PCM 写成同格式 WAV；ticker 每产出一帧写一帧（含 deafen 的零帧、无 speaker 的静音帧）；若 tick 序号跳空（如队列满丢帧）零填充，时间轴不压缩。
- **写入方式**：发送任务 / ticker 只做 `try_send` 到**有界队列（256 帧）**，由独立 writer 线程（`ycall-dump-sent` / `ycall-dump-mix`）做字节序转换与文件 I/O；**不碰音频回调**（回调仍不加锁、不分配、不写文件）。队列满丢帧计入 `dump_*_dropped`，I/O/乱序计入 `dump_errors`。
- **`CallStats` 新字段**：`dump_sent_frames`、`dump_sent_dropped`、`dump_mix_frames`、`dump_mix_dropped`、`dump_errors`；`call` 每秒行尾部（启用时）打印 `dump sent N 帧（丢 D）/ mix M 帧（丢 D）/ 错误 E`，结束总结打印文件路径与总计数。两个参数不能指向同一个文件；无法创建文件时 `VoiceCall::start` 直接报错。
- 用法：`call.exe ... --dump-sent D:\logs\alice-sent.wav --dump-mix D:\logs\alice-mix.wav`。
- **测试**：`dump.rs` 单测（sent 零填充 + 尾部补齐、mix 跳 tick 零填充、乱序跳过、坏路径）；ignored 集成测试 `dump_sent_and_mix_wavs_over_real_server`（真实服务端 + FakeAudio：sent WAV 帧数=采集 46，0..17 零、17..19 预滚原帧、20..25 语音、26..40 hangover、41..45 零、`dump_sent_frames=24`；mix WAV 帧数=ticks 且含 B 的音频）。

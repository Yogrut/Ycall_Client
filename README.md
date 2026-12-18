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

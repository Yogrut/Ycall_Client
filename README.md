# Ycall 原生客户端

Windows 桌面客户端，**Rust + GPUI**（`gpui-kit 0.9.1`）。界面与逻辑全部在 Rust 内，不依赖 Qt/QML、C++ 或 .NET。

## TLS 客户端接入与 TOFU 策略（2026-12-27 / 2026-12-28）

- 控制 WS 改用 `tokio-tungstenite 0.29` 的 `connect_async_tls_with_config` + `Connector::Rustls`；`rustls 0.23.46` + `ring`，只启用 TLS 1.3；移除 native-tls/SChannel 控制栈；`ycall-core` 的 Windows 依赖树无 native-tls/SChannel，`rustls` 与 `ring` 各一份。
- 独立模块 `crates/ycall-core/src/tls.rs`（不依赖 axum/reqwest 类型）：自定义 `ServerCertVerifier` 只接受 `server-certs.json` 中的 SPKI SHA-256 pin，校验证书 SAN `urn:ycall:server:<uuid>` 与有效期；无系统根/无回退；TLS 1.3 握手签名委托 `rustls::crypto::verify_tls13_signature`；关闭会话恢复与 0-RTT（`Resumption::disabled()`、`enable_early_data=false`）。
- **首次连接 TOFU（默认静默；严格模式可选）**：默认首次连接/新 origin 不询问，静默接受并在收到有效 Welcome 后保存 `server-pins.json[origin]` 与 `server-certs.json[UUID]`；`call` 在成功记住后只打印一行 `已记住服务器指纹 <43 位指纹>（服务器 <UUID>）`。`--confirm-new-servers`（脚本 `-ConfirmNewServers`）启用严格模式：首次/记录不全仍走两阶段确认——探测连接先关闭、独立 120 秒超时（不计入 10 秒连接/12 秒握手超时）、输入 `y`/`yes`；确认后第二次握手固定刚确认的 `(UUID, SPKI)`，收到有效 Welcome 后才落盘。`--trust-fingerprint <43 位 base64url 指纹>` 在首次/记录不全且匹配时可非交互预置（严格模式也不再询问）；错误在 Auth 前拒绝，不覆盖已有 pin，也不能代替变更确认。`--reset-pin <UUID>` 仍清除该 UUID 的证书 pin 和指向它的 origin pin；清除后按首次策略处理（默认静默；严格模式询问）。
- **指纹或 UUID 变化**：无论默认/严格模式或是否带 `--trust-fingerprint`，都显示醒目警告并**完整**列出旧/新指纹（UUID 变化也列出旧/新 UUID），必须输入 `y`/`yes` 明确确认；拒绝、超时或 Auth 前失败都不发送登录信息、不修改 pin。接受后，在有效 Welcome 之后更新记录：同 UUID 用新指纹替换旧指纹；UUID 变化把 origin 改指新 UUID 并写入新指纹，旧 UUID 的证书记录保留（由 `--reset-pin` 清理）；始终先写证书 pin、后更新 origin。变更接受路径仍为两阶段：探测连接**不带 pin、只取证书和 Challenge、不发送 Auth、取到后立即关闭** → 用户确认 → 正式连接以刚确认的身份作为内存预置 pin。没有确认回调时变更一律拒绝（fail closed），不静默接受。
- **自动重连遇变化**：自动重连遇到指纹或 UUID 变化立即终止，绝不自动接受、不弹确认、不修改任何记录；`Connection::subscribe()` 发出 `ConnectionEvent::ServerIdentityChanged`（含变化类型、旧/新 UUID、完整旧/新指纹，不含地址/端口）；当前界面尚未消费该事件。手动重新连接可走醒目的变更警告确认。
- **存储**：`server-pins.json`、`server-certs.json`、`settings.json`、`identity.dpapi` 的格式与字节语义不变；普通首次成功连接只在 `server-pins.json` 新增该 HTTPS origin 条目，新文件仅 `server-certs.json`（UUID→SPKI 列表；≤64 KiB、≤100 UUID；临时文件 + fsync + 原子替换；损坏/超限 fail closed 并保留原文件）。普通重连/未变化连接的 pin 文件保持字节不变。
- **地址与默认端口**：默认控制端口为 **21847**（仓库公开默认；部署必须换成自己选择的非常用端口）。书签/`--server` 支持域名/IP、域名:端口、IP:端口及 `https://`/`wss://`；省略端口时使用 21847，显式端口（包括 `:443`）原样保留，不再默认走 443；默认协议为 https，`http/ws` 仅在显式 `--allow-insecure` 且回环时允许，非回环一律拒绝并警告；旧 `http://` 书签不自动升级、不复用旧 HTTP pin。**无端口的旧书签会从 443 转到 21847；旧的 `https://host` pin 记录不会自动沿用，首次连接按当前 TOFU 策略静默记住**（需要人工确认时使用 `--confirm-new-servers`）。日志/输出不打印服务器地址、PEM、token；只显示服务器 UUID 与完整指纹。
- **默认端口公开**：服务端仓库公开默认同样是控制/文件 TCP 21847、语音 UDP 27613、仅回环健康检查 TCP 29158（健康默认不监听）；这些默认值公开且只用于本机/示例，实际部署必须全部换成自己选择的非常用端口。
- 控制台联调入口：`cargo run -p ycall-voice --example call -- --server HOST[:PORT] --channel lobby --nickname alice`（省略端口使用默认控制端口；可选 `--confirm-new-servers`、`--trust-fingerprint`、`--reset-pin`、`--allow-insecure`、`--no-fec` 等）。`cloud-call.ps1` 已同步：支持域名/IP 与可选端口、默认 https、`-ConfirmNewServers`/`-NoFec`/`-AllowInsecure`/`-TrustFingerprint`/`-ResetPin`，不显示具体端口号与服务器地址。
- 未做（按范围）：HTTP 文件客户端、独立文件端口、GPUI 首次信任界面、双 pin 轮换、Challenge 签名。`ycall-client` 的 GPUI 尚未接入变更确认回调与自动重连事件；默认首次连接按 TOFU 静默记住，严格模式或变更需要后续 UI 提供确认回调。

## 客户端聊天与附件（feat/client-chat，2026-12-29）

- **范围**：在 `ycall-core` 增加聊天历史、实时消息合并、聊天附件上传/发布/下载/缩略图/预览能力，并在 `call` 示例加入 `chat` 子命令用于手工冒烟。**未修改**服务端、既有语音/Noise 协议、GPUI 界面、频道文件区与既有数据文件格式；不带 `chat` 的旧语音调用参数与行为保持兼容。旧 Web 前端/服务端对聊天的展示不在本次范围，客户端只按服务端 Challenge 的 `chat_history` 能力协商。
- **公开 API**：`Connection::chat()` / `chat_with_options(ChatOptions)` 返回 `ChatHandle`；`ChatHandle` 提供 `snapshot`、`wait_loaded`、`load_older`、`refresh`、`send_channel_text`、`send_server_text`、`attachment_limits`、`upload_attachment`、`publish_attachment`、`download_attachment`、`fetch_thumbnail`、`fetch_preview`、`fetch_image`。上传/下载是异步句柄（`progress()`、`cancel()`、`finish().await`），同一 `Connection` 不会另开控制 WebSocket。`ChatOptions` 可配置每页条数（默认 50，最大 100）和重连补齐页预算（默认 20）。
- **会话令牌仅内存**：只接受 Welcome 中合法的 `session` 字段，保存在 `Zeroizing<String>` / 内存会话槽中；不写入 `Status`、日志、`server-pins.json`、`server-certs.json`、`settings.json` 或 `identity.dpapi`。断开、重连和切换世代时清除；HTTP 请求只在内存中临时读取，不跟随重定向、不发 `Origin`。
- **附件 HTTP**：附件请求复用现有 SPKI 证书 pin 校验（TLS 1.3，无系统根回退，仅使用 `server-certs.json` 的固定证书）；上传前先 `GET` 限额预检，超限在本地拒绝并提示“请上传到频道文件”（不发起 PUT）；上传流式进行并报告进度；下载先请求 ticket，再使用无 Bearer 的一次性路径，临时文件写入同目录并原子改名；目标已存在默认拒绝，`DownloadTarget::overwrite` 才能覆盖。缩略图响应上限 **8 MiB**、预览响应上限 **16 MiB**，超限直接报错。取消上传/下载、断线、切频道会取消对应 HTTP 任务。
- **历史与实时合并**：服务端消息按 `(created_at, seq)` 排序、按 `seq` 去重；缺少 `seq` 的旧服务端实时消息按本地到达顺序插入；历史页、实时事件和翻页结果统一升序合并。频道时间线按当前频道隔离；服务器广播使用独立时间线。
- **重连补齐**：断线时固定上次已知的锚点 `seq` 集合，重连后从最新页起向前补齐，直到命中旧锚点；最多 **20 页 × 100 条**。若在预算内没有命中旧锚点，则重置为已补齐的最新窗口并置 `catch_up_truncated=true`，**不会把缺口伪装成完整历史**；补齐失败保留旧时间线/锚点和 `gap_warning`，等待重试或用户翻页。
- **旧服务端降级**：Challenge 缺失 `chat_history` 或为 `false` 时，客户端不发送 `history` 请求；`ChatSnapshot.chat_history=false`、`degraded_reason` 给出说明，能力标记 `history=false`/`attach_files=false`。实时频道文字、服务器广播和发送仍可用（事件缺少 `seq`/`created_at` 也可显示）；**所有附件入口整体禁用**，统一返回 `AttachmentsUnsupported`，界面提示“此服务器版本过旧，不支持附件”，不会尝试 v16 附件接口。
- **磁盘与内存**：客户端不持久化聊天消息、附件或会话令牌，历史/实时窗口仅在内存中；现有数据文件格式不变。本轮**不设客户端内存硬上限**（重连窗口与历史翻页仅受页预算约束），后续由 GPUI 虚拟列表/窗口化接入时再评估；单条消息与单页大小仍受服务端协议约束。
- **GPUI 现状**：本轮只完成 `ycall-core` 与 `call chat`，GPUI 尚未接入聊天/附件界面与虚拟列表；旧 `call` 语音路径不变。

### `call chat` 手工冒烟命令

仅面向**开放准入的测试服务器**；本轮不提供密码/频道密码命令行参数（服务端 Challenge 要求密码时会按既有的“请输入连接密码”失败）。所有命令都会复用所选数据目录中的身份与 pin；`--json` 输出到 stdout，信任提示/进度/错误输出到 stderr。

```powershell
# 子命令与通用选项（需要 Windows 音频依赖已构建；本子命令不打开音频设备）
cargo run -p ycall-voice --example call -- chat --help

# 通用参数示例（HOST:PORT 用测试服务器真实回环地址；不要写入报告/仓库）
$common = @('--server', '127.0.0.1:<PORT>', '--nickname', 'alice', '--data-dir', '.\smoke-data')

cargo run -p ycall-voice --example call -- chat limits @common --json
cargo run -p ycall-voice --example call -- chat send   @common --scope channel --text "hello" --json
cargo run -p ycall-voice --example call -- chat send   @common --scope server  --text "broadcast" --json
cargo run -p ycall-voice --example call -- chat history @common --scope channel --limit 50 --pages 2 --json
cargo run -p ycall-voice --example call -- chat watch  @common --scope both --seconds 5 --json
cargo run -p ycall-voice --example call -- chat upload @common --file .\synthetic.png --name synthetic.png --json
cargo run -p ycall-voice --example call -- chat publish @common --id <ATTACHMENT_ID> --caption "caption" --json
cargo run -p ycall-voice --example call -- chat download @common --id <ATTACHMENT_ID> --output .\out.png --json
cargo run -p ycall-voice --example call -- chat thumbnail @common --id <ATTACHMENT_ID> --output .\thumb.bin --json
cargo run -p ycall-voice --example call -- chat preview   @common --id <ATTACHMENT_ID> --output .\preview.bin --json

# 首次连接若不想自动记住临时服务器证书，可加 --confirm-new-servers；
# 临时回环明文测试可加 --allow-insecure（仅回环）。测试结束请停止临时服务端并删除临时数据/样本。
```

`identity` 子命令只打印本机 UID/公钥（用于临时服务端 `init-admin`），不包含私钥。`watch` 的 `--json` 为逐行 NDJSON；`history` 到达 `--pages` 上限或没有更旧页时停止。`upload` 只上传不发布，`publish` 才产生可见的聊天消息。

聊天回归命令（不需要真实服务端的 mock 测试默认运行；真实临时服务端联调默认 `#[ignore]`，需要 v17 `ycall-server`）：

```powershell
cargo test -p ycall-core --lib --test chat_mock --offline
$env:YCALL_SERVER_BIN = "D:\path\to\Ycall_Server\target\debug\ycall-server.exe"
cargo test -p ycall-core --test chat_interop --offline -- --ignored --nocapture --test-threads=1
```

`chat_mock` 覆盖旧服务端 `chat_history` 缺失/显式 `false` 降级、历史权限拒绝映射、附件权限与令牌不落盘；`chat_interop` 用临时数据库/随机回环端口/合成身份覆盖发送与历史字段、分页与字节预算、重连补齐、权限/限流/损坏图片、附件限额与下载校验。测试产生的日志与样本均只在临时目录，不提交仓库，也不连接真实部署服务器。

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
- 新增（feat/client-chat）：`ycall-core` 聊天/历史/附件能力与 `call chat` 冒烟入口；GPUI 尚未接入聊天/附件界面，旧 Web 状态不变。
- 未实现：原生 UDP 语音与音频设备（控制通道准入不代表音频就绪）、文件与图片、身份/书签跨设备同步、好友与跨 ID 聊天。

## 语音传输集成测试

`ycall-voice` 的 `transport`、`codec_loopback`、`call` 集成测试需要真实的 **`feat/tls-server`** 服务端（TLS 1.3 + 临时 DB），默认 `#[ignore]`，不会随普通 `cargo test` 运行。测试用测试用直通 `KeyProtection`（不走 Windows DPAPI）；首次连接按默认静默 TOFU 记住当前临时服务器证书（TOFU/严格模式/变更/事件/指纹/重置的专门测试见 `ycall-core/tests/tls_trust.rs` 与 `tls_interop.rs`）。Linux 也可跑非 Windows 音频部分。

```powershell
# 在 Ycall_Server 仓库（feat/tls-server）构建
cargo build -p ycall-server

# 在本仓库
$env:YCALL_SERVER_BIN = "D:\SYStemFiles\文档\Git repository\Ycall-repos\Ycall_Server\target\debug\ycall-server.exe"
cargo test -p ycall-voice --test transport -- --ignored --nocapture
cargo test -p ycall-voice --test codec_loopback -- --ignored --nocapture
cargo test -p ycall-voice --test call -- --ignored --nocapture
```

`tls_interop.rs` 在 `YCALL_SERVER_BIN` 指向 `feat/tls-server` 二进制（或存在兄弟仓库 debug 构建）时运行真实联调；未构建时跳过并提示。所有联调用临时数据库/临时端口/合成身份，不连接真实服务器。集成测试用临时数据库和随机端口启动服务端，两个客户端各自用临时身份登录、加入语音频道、完成 UDP 语音握手，然后检查 100 个合成帧的转发以及伪造/重放/超长包被拒后连接仍存活；`call` 测试覆盖断线重连、takeover、媒体重建、抖动/FEC 等路径。

`codec_loopback` 检查 Opus 编码 → 真实服务端转发 → 解码后的对齐 SNR（阈值 12.0 dB；实测 15.09 dB，留约 3 dB 余量）。

## Opus 编解码与文件回环

- `ycall_voice::VoiceEncoder`：48 kHz 单声道、20 ms（960 采样）帧、VoIP 应用类型，`new()` 默认 28 kbps、FEC off、DTX off；`VoiceCall` 的 7a 默认经 `apply_fec` 开固定 FEC hint20（`--no-fec` 关闭），DTX 始终 off。
- `ycall_voice::VoiceDecoder`：每个说话者一个实例；`decode(Some(packet))` 正常解码，`decode(None)` 做丢包补偿；`decode_fec(next_packet)` 用下一个包做带内 FEC 恢复。三者都返回 960 采样。
- `ycall_voice::JitterBuffer`：按说话人的抖动缓冲。seq 按 u16 回绕比较；epoch 切换或到达间隔 >500 ms / ts 跳变 >1 s 时视为新的说话段并重新同步（该样本不计入抖动估计）；目标延迟 `clamp(base + 2·EWMA抖动, min, max)`，默认 60 ms、最大 200 ms；缺帧时下一包带 LBRR 就用 `decode_fec`，否则 `decode(None)` PLC；连续丢包超过 5 帧输出 `Silence` 并等待重同步；缓冲上限 500 ms；播放锚点取最近 100 个包 `arrival − seq×20 ms` 的最小值（跟随时钟漂移）。
- `ycall_voice::Mixer`：按 slot 管理多个说话人（每人独立 VoiceDecoder + JitterBuffer），每 20 ms 输出 i32 累加、限幅到 i16 的混音 PCM；未知 slot 先缓存最多 8 帧，`set_slots`（来自 Snapshot.members）后灌入；说话人 5 秒无包回收；epoch 变化时重建该 slot 的解码器。

文件回环示例（先自行启动一个带语音频道的 `feat/tls-server` 服务端；下面用 `HOST[:PORT]`，省略端口时使用默认控制端口）：

```powershell
cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --out voice-loopback.wav
# 也可以读 48 kHz 单声道 16-bit PCM WAV：
cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --wav input.wav --out voice-loopback.wav
# 模拟 10% 下行丢包（开 FEC，并同时报告无 FEC 基准的 SNR 与编码码率）：
cargo run -p ycall-voice --example loopback -- --server HOST[:PORT] --loss 0.1 --out voice-loopback.wav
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
cargo run --release -p ycall-voice --example call -- --server voice.example --channel 大厅 --nickname alice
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

## 语音通话 5d-1（阶段一）：延迟观测（不改默认行为）

分支 `feat/voice-latency`，基点 `fee75d0`。本阶段只加观测/统计/事件打印，**不改**默认参数（播放环目标 3 帧、抖动 base/min 60 ms、自适应系数 2.0、EWMA 16）、VAD/PTT/编码/缓冲算法。阶段二（参数开关、`--input-file`、`--fake-audio`、timing sidecar、`--dump-arrivals`、离线 trace 重放）尚未加入。

### RTT 探测与每秒“延迟估算”

- **RTT 探测**：supervisor 每 **1 s** 发一个加密 `PING`，9 字节载荷 = `[PING, token u64 BE]`；服务端现有逻辑把 `[1..9]` 原样回显、首字节改 `PONG`（**不改服务端**）。`VoiceSession::recv()` 遇到 9 字节 `PONG` 时先交给 `RttTracker` 匹配 token → RTT = now − send，再 `continue`（与旧行为相同：PONG 本来就被丢弃）。**保活 PING/PONG（token=0）完全不变**：`keepalive_payload()` 仍是全 0，`on_pong(0)` 直接忽略，不产生 RTT 样本（有单测）。未知/重复/过期 token 也忽略。`CallStats.rtt: Option<RttStats>`（last/min/mean ms、samples）。
- **延迟估算** `CallStats.latency: Option<LatencyEstimate>`（`ycall_voice::LatencyEstimate`）：接收侧、单向、稳态期望值（缺远端音频的 jitter 目标或缺 RTT 时为 `None`）。`call` 示例在每秒统计行后打印：

```
延迟估算: 端到端 ≈ 178.0 ms = 20.0(采集帧) + 10.0(采集回调) + 6.7(采集重采样) + 1.5(网络：本端到服务器 RTT/2) + 60(抖动目标) + 58.0(播放水位) + 10.0(输出回调) + 0.0(输出重采样) | RTT 3.0 ms（min 2.1 / 平均 2.9 / n=14）
```

  - 六项必需：**采集帧 20 ms**（一帧凑满才编码；实际平均 ~10 ms，按 20 是保守上界）；**采集回调** = `input_callback_frames_last / input_sample_rate`；**网络单程 = 本端到服务器 RTT/2**（不是端到端真实单程：假设往返对称，且用本端 RTT 代表对端→服务器的路径；服务端与某一端同机时该端 RTT≈0，该项与“两端 RTT/2 之和”会失真）；**抖动目标** = `jitter_target_delay_ms`；**播放环水位** = `ring_level_frames × 20 ms`；**输出回调** = `output_callback_frames_last / output_sample_rate`。另计入 `AudioIo` 已暴露的**输入/输出重采样延迟**（48k 帧 /48 → ms，本机 44.1k 麦 ≈ 6.7 ms；48k 输出 0）。
  - 不计（误差/盲区）：Opus 编解码耗时/算法延迟、服务端排队、接收/ticker 调度、Windows 音频引擎、ADC/DAC 硬件、OS 调度、Wi-Fi 省电等；绝对精度约 ±20–40 ms，适合相对比较。
  - 报告模板必须含一行：**“两端 RTT/2 之和 = 本端A RTT/2 + 本端B RTT/2”**；并注明服务端与某一端同机（本机部署中服务端在主电脑 = alice 端）时该端 RTT≈0、两项都失真，不能当两端真实往返。
  - `CallStats` 另增 `jitter_buffered_packets_max_speaker`（当前各 speaker 缓冲包数最大值；高水位事件用它）、`jitter_high_events` / `jitter_burst_events`。
- **`CallAudioStats` 新字段**（Windows `AudioIo` 映射；FakeAudio 为 0）：`stream_errors_xrun/device_changed/other`、`stream_error_events_dropped`、`input_callback_frames_last`、`output_callback_frames_last`、`input_sample_rate`、`output_sample_rate`、`input_resampler_delay_frames`、`output_resampler_delay_frames`。

### 播放环水位 min/max 修正

- 之前 `record_level()` 只在 `prefill_silence()` / `write_frame()` 后调用；输出回调 `pipeline.fill()` 抽走数据后不记录，而 `stats().level_frames` 读实时 `queue.len()` → 会出现“当前值 < 记录的 min”。现在：
  1. `PlaybackRing::stats()` 把实时 `live = queue.len()` 折进返回的 min/max：`min = min(recorded_min, live)`、`max = max(recorded_max, live)`，返回快照恒有 `level_min_frames ≤ level_frames ≤ level_max_frames`；
  2. 输出回调 `pipeline.fill(...)` 之后调用 `playback.record_level()`（仅 `ArrayQueue::len` + 原子 min/max，无锁无分配）→ min 反映回调抽水后的真实低水位（旧日志 min 2.90 是虚高）。
- 单测：`playback_ring_level_min_max_always_contain_the_current_level`（prefill 3 → 写 2 帧 → 反复读 480 样本，每步断言 min ≤ 当前 ≤ max；空环 0/0/0；drain 后 min 跟随）。
- **验收改用相对护栏**：报告先列 G0 基线（用新统计量出的 `ring_level_min_frames`）；其他组 `min_g ≥ min_G0 − 1.0 帧`，且 `underrun == 0`。

### stream_errors 分类计数 + 每次事件一行

- 计数在 cpal error callback 内按 `stream_error_kind_code` 分类（`Xrun`=12、`DeviceChanged`=2、其余=other），原子自增；`AudioStats` / `CallAudioStats` 有分类字段，`CallStats.stream_errors_xrun/device_changed/other` 由 supervisor 每轮同步（**失败那一轮也先更新**，所以 Failed 后计数仍准确）；`stream_errors` 总数保留。`call` 每秒行显示 `stream_errors N（Xrun a / DeviceChanged b / 其他 c）`，结束汇总同。
- 事件时间戳：`AudioIo` 在创建共享状态时记 `started_wall_ms`，`StreamErrorEvent.wall_unix_ms = started_wall_ms + elapsed_ms`（不改回调路径）；`CallStreamError` 同步带 `elapsed_ms` / `wall_unix_ms`。`FakeAudio::simulate_stream_error` 也记录实际 wall 时间并分类计数。
- supervisor 每 50 ms 轮询 `stream_error_events()`，**每个新事件（含 Xrun/DeviceChanged）先打印一行再按原规则判定致命**（非 Xrun/DeviceChanged 仍立即 `Failed`，原因格式不变）：

```
[2026-12-19T17:00:01.234Z] stream_error: 输入流 Xrun（elapsed 2 ms）— 累计 Xrun=1 / DeviceChanged=0 / 其他=0；最近 RTT 3.0 ms（Live+42.3s）
```

  时间戳是**事件发生时间**（UTC 毫秒，`Z`；不写死本地偏移），带 `Live+秒` 与最近一次 RTT（无样本打 `—`）。事件日志溢出（`stream_error_events_dropped` 增加）另打印一行“事件日志溢出 N 条（按种类计数仍完整）”。
- 时间格式：`wallclock::format_unix_ms_utc()`（纯函数、无新依赖；单测 epoch/闰日/跨年/毫秒）。

### 抖动缓冲事件日志（高水位 + late/overflow 突增）

- supervisor 每 50 ms 读 `CallSnapshot`：`jitter_buffered_packets_max_speaker`（**单 speaker 最大的当前缓冲包数**；`Mixer::max_speaker_buffered_packets()` 新方法；无 per-speaker 数据时回退合计并留 TODO）、`mixer_totals.late`、`mixer_totals.overflow_dropped`。纯逻辑 `events::JitterEventDetector`（注入 `Instant`/wall，单测）：
  1. **高水位**：`buffered ≥ 15` 开始 episode（记开始 UTC/Instant/peak，持续更新 peak）；`< 15` 结束 → 输出开始 UTC、峰值、持续 ms、期间 late/overflow 增量；通话结束时仍开则 flush。
  2. **突增**：`late + overflow_dropped` 增量在 **1 s 滑窗内 ≥ 3 包**触发；持续累计与 peak；**1 s 无新增**收尾（或通话结束 flush）→ 输出开始 UTC、late/overflow 增量、峰值、持续 ms。

```
[2026-12-19T17:00:01.234Z] jitter-high: 峰值 18 包（单 speaker 最大；≥15），持续 340 ms；期间 late +0 / overflow +0；最近 RTT 3.0 ms（Live+42.3s）
[2026-12-19T17:00:03.100Z] jitter-burst: 1.0 s 内 late +4 / overflow +2（≥3），峰值 12 包（单 speaker 最大），持续 480 ms；最近 RTT 3.0 ms（Live+44.2s）
```

  检测延迟 ≤50 ms，时长分辨率约 50 ms；事件只在 supervisor 线程打印（不在 ticker/回调）。`CallStats.jitter_high_events / jitter_burst_events` 为已打印事件数。

### 阶段一测试

- 单测：ring 水位 invariant；`events::tests::*`（高水位/突增/窗口/安静收尾/同时/格式化）；`wallclock::tests::*`；`session::tests::rtt_tracker_measures_round_trip_and_ignores_keepalive_token_zero`、`pong_token_parses_only_nine_byte_pong_bodies`；`call::tests::latency_estimate_*`、`stream_error_event_line_has_utc_kind_counts_and_rtt`。
- ignored（真实服务端 + FakeAudio，无需声卡）：新增 `rtt_probe_and_latency_estimate_over_real_server`（≥2 个 RTT 样本、无远端音频时 latency=None、B 发音频后 estimate 六项 + FakeAudio 0 项）；`stream_errors_fail_the_call_with_reason_but_xrun_is_benign` 增加 Xrun/DeviceChanged/other 分类计数与 wall 时间断言。
- 命令：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、`cargo test --workspace --offline`，以及 ignored 的 `call`/`transport`/`codec_loopback`（`YCALL_SERVER_BIN`）。

**阶段一真实设备 smoke（2026-12-19，本机回环、服务端与两端同机）**：两个 `call`（真实麦克风/耳机，`--no-vad`，11 s / 9 s）——`延迟估算` 稳定在 **185.1 ms** = 20.0(采集帧) + 10.2(采集回调) + 6.7(采集重采样) + 0.2(网络 RTT/2) + 80(抖动目标) + 58.0(播放水位) + 10.0(输出回调) + 0.0(输出重采样)，RTT 0.3–1.6 ms；**新水位统计 min 1.90 / max 3.90（当前 2.90）**，underrun 0；启动 1 次输入 Xrun 打印了带 UTC + 最近 RTT 的事件行；缓冲最大 6 包（未达 15，不触发高水位事件）。注意：此处服务端与两端同机 → network 项≈0，仅验证格式与数值 sanity；EasyTier 网络下的基线/对比在阶段二报告里。

## 语音通话 5d-2a：参数开关 + arrival trace + 离线重放

阶段二拆成 2a / 2b。**2a（本节）**：`JitterConfig` 新字段 + `call` 调参开关、`--dump-arrivals`、离线重放工具与单测。**2b（尚未加入）**：`--input-file`、`--fake-audio`、dump timing sidecar、click 单机测量、trace 采集（含真人停顿 WAV+VAD、负载下载在录 trace 接收端）与最终试验。**默认值仍是 3 帧 / 60 ms / 60 ms / 2.0 / 16；不加新开关时行为不变。**

### JitterConfig 新字段 + call 开关

- `JitterConfig.adaptive_factor: f64`（默认 **2.0**）：`target = clamp(base + adaptive_factor × J, min, max)`（再按 20 ms 取整）。
- `JitterConfig.jitter_smoothing: f64`（默认 **16.0**）：`J += (deviation − J) / smoothing.max(1.0)`（EWMA 除数）。
- `JitterConfig::validate()`：`base 20..=400`、`min ≤ base`、`max ∈ base..=500`、`factor 0..=4`、`smoothing 2..=64`。
- `call` 新开关（都不改默认）：`--playback-target-frames N`（1..=5，默认 3 → `AudioConfig.target_level_frames`）；`--jitter-base-ms N`（默认 60）；`--jitter-min-ms N`（默认 60；`min > base` 报错；**只给 `--jitter-base-ms <60` 时 min 自动跟随 base**，避免被默认 min=60 夹回而白改）；`--jitter-adaptive F`（默认 2.0）；`--jitter-smoothing N`（默认 16）。
- 启动时打印 `调优参数: 播放环目标水位 N 帧 | 抖动 base X ms / min Y ms / adaptive A / smoothing S（默认|试验覆盖）`；非法值直接报错（`--playback-target-frames` 超出 1..=5、`JitterConfig::validate` 失败、dump 路径冲突）。

### `--dump-arrivals FILE.csv`

- 每次 `session.recv()` 返回的 AUDIO 帧写一行；**在入有界 recv 队列之前记录** → 队列满导致音频帧被丢时 trace 仍完整（丢帧照旧计入 `recv_queue_dropped`）。
- CSV 列：`arrival_us,seq,ts,epoch,len,slot,payload_b64`。`arrival_us` = 从**首个收到 AUDIO 帧**起算的单调微秒；`len` = Opus 载荷字节数；`slot` 用于多 speaker 分轨；`payload_b64` = 原始 Opus 包（没有它就无法真实解码，PLC/FEC 统计会失真）。文件头有 `#` 注释说明。
- 写入：`ArrivalDumpHandle`（`sync_channel(256)` + 独立线程 `ycall-dump-arrivals`，recv 任务只 `try_send`；不阻塞 recv 队列/回调）。`CallConfig.dump_arrivals`；`CallStats.dump_arrivals_frames / dump_arrivals_dropped / dump_arrivals_errors`，`dump_errors` 含 arrivals；`call` 每秒 dump 后缀与结束汇总加入 arrivals 计数。
- **含真实语音载荷，不得入库**：只放 `_smoke/`（已 gitignore）；`.gitignore` 新增 `*.arrivals.csv`；不要把 trace 复制进仓库。
- 2a 里采集 trace 仍需真实 `call`（`--fake-audio` / `--input-file` 在 2b 才有）。

### 离线重放工具（主试验的判定工具）

- 库 `ycall_voice::replay`：`ArrivalRow` / `ArrivalTrace` / `parse_arrivals_csv` / `parse_arrivals_file` / `ReplayOptions` / `ReplayCounts` / `ReplayPhaseSummary` / `ReplaySummary` / `replay_trace` / `replay_presets` / `parse_config_spec` / `describe_config`。示例：`examples/replay_arrivals.rs`。

```powershell
cargo run --release -p ycall-voice --example replay_arrivals -- `
    --trace _smoke\trace-load.arrivals.csv --preset all `
    [--slot 2] [--tail-ms 2000] [--phases 0,5,10,15] [--verbose] `
    [--config "base=40,min=40,factor=1.5,smoothing=16,max=200"]
```

- **虚拟时钟、确定性**：每个 `(config, ticker 相位)` 新建 `JitterBuffer::with_config` + `VoiceDecoder`；tick 步进 20 ms（`arrival_us` 微秒），在 tick 前把 `arrival_us ≤ t` 的行按顺序 `push`（arrival 用真实到达时刻）；`target_delay_ms` 在 `[first_arrival, last_arrival]` 的 tick 上采样；**全部行已推送且缓冲为空即停**（`tail_ms` 只是上限，不制造 trace 结束后的伪 PLC/resync）；输出 `target p50/p95/max`（合并相位样本）与 `late / PLC / FEC / resync / played / overflow / decode_errors / new_segments` 等（`JitterStats`）。
- **相位扫描**：默认 `--phases 0,5,10,15` ms（真实 ticker 与到达相位未知）；`--verbose` 打每相位；表格计数取各相位逐字段最大值（**worst**，保守护栏）。
- 预设：`G0` 默认；`G2` base/min 40；`G3` factor 1.5；`G4` base 40 + factor 1.5；`G5` base 40 + factor 1.0（`G1` 是 ring 水位组，不改 JitterConfig，不能用重放判定）。`--config` 支持 `base/min/max/factor/smoothing`。
- **FEC** 只在编码器开 LBRR 时非 0（7a 起 call 默认 FEC hint20；replay 工具不设置编码器）；重放不包含网络/播放环/声卡，只评 JitterBuffer 行为。

### 2a 测试

- 单测：`jitter.rs` 新字段默认值（默认行为不变）、adaptive_factor 缩放/夹取、jitter_smoothing 对 EWMA 的影响、`validate`；`replay.rs` CSV 往返/错误解析、clean trace 4 相位确定性（played 60、late/PLC/resync 0、target 60）、**合成 5 包延迟 50 ms 到达 trace：G0 base60 全吸收（late 0）而 base40 出现 late/PLC**（证明能区分 20 ms 级差异）、presets/config 校验；`arrival_dump.rs` 写入→解析回环（payload/slot/µs）。
- ignored（真实服务端 + FakeAudio）：`dump_arrivals_records_trace_before_a_dropping_recv_queue_over_real_server` —— `recv_queue_frames: 1` + B 25 包 1 ms 突发 → `recv_queue_dropped > 0`，且 `dump_arrivals_frames == recv_frames`、trace 行数 == `recv_frames`、payload 可被真实 `VoiceDecoder` 解码。
- 现有 8 项 ignored call 测试 + codec/transport 不回归；fmt/clippy/test 通过。

**2a 真机 smoke（2026-12-19，本机回环）**：B 用 `--jitter-base-ms 40 --jitter-min-ms 40 --jitter-adaptive 1.5 --playback-target-frames 2 --dump-arrivals trace.arrivals.csv`，A 默认；B 日志显示 `调优参数 ...（试验覆盖）`、抖动目标 40→60 ms、水位 `1.90（min 0.90 / max 2.90）`、`underrun 0`、`arrivals 500 行（丢 0）`，`延迟估算` 约 125–145 ms（A 默认约 185 ms）。用该 trace 跑 `replay_arrivals --preset all`：500 行、真实 payload 全部解码成功、`played 500 / late 0 / PLC 0 / FEC 0 / resync 0 / decode_err 0`，target p50 分别为 G0 80 / G2 60 / G3 80 / G4 60 / G5 40 ms——证明采集→重放链路可用；EasyTier/负载对比在 2b。

## 语音通话 5e：N6 默认 + 4a 追赶（低能量丢帧）

> 以上 5d-2a 等章节描述的是当时行为；5e 起以下默认生效。

- **默认 `JitterConfig`（N6）**：直方图目标 `q=0.95`、`slow=0.999`、`fast=0.99`、`min_packets=100`、`base/min/max=60/60/120`；seq 跳变 ≥5 帧开启 warm-up（前 4 包不进抖动估计）；`end_grace_ms=60`；`max_buffer_ms=500`；**catch-up 默认开启**（`catchup.enabled=true`，默认 headroom 300 → 800 ms 软上限；`--no-catchup` 关闭）。旧基线 `G0`（EWMA、max 200、无 warm-up/end-grace，catch-up 关）、`N0`–`N5`（target-only，catch-up 关）与 `C600`（headroom 100）、`C800`（N6/headroom 300 兼容别名）仍作为 replay presets 保留。
- **4a 追赶（默认开启；`--no-catchup` / `catchup=off` 关闭；`--catchup` 保留兼容）**：`excess_ms = buffered_ms − target_delay_ms`；`trigger=80 ms`（4 帧，1 tick 确认）→ `Active`，`stop=40 ms`（2 帧）→ `Cooldown 200 ms`。`Active` 时，若当前帧为 `Frame` 且 RMS < **−40 dBFS**、下一帧已缓冲且**已 due**，则丢弃当前帧并在同一 tick 播下一帧（消费 2 帧、输出 1 帧）；不提前播放、不改 due 调度、不做时间伸缩（4b 才做 WSOLA）；`played` 只计实际输出帧，`catchup_dropped_frames` 单列。
- **软上限**：启用 catch-up 时 buffer 有效上限 = `max_buffer_ms + overflow_headroom_ms`（默认 headroom 300 → 800 ms/40 帧；`C600`=100→600 ms/30 帧）；仅超过软上限才按旧逻辑丢最老包并计 `overflow_dropped`。
- **紧急兜底（默认开）**：`excess_ms > 240` 且持续 >1 s 期间无低能量丢帧 → 丢最老包直到 `buffered ≤ target + stop`（目标+40 ms），不是一次清空；开关 `catchup.emergency_enabled`（CLI `--catchup-emergency` / `--no-catchup-emergency`，replay `emergency=off`）；计数 `catchup_emergency_events` / `catchup_emergency_dropped_frames`。
- **`call` CLI**：默认开启 catch-up；`--no-catchup` 关闭（`--catchup` 保留兼容）；`--catchup-headroom-ms`、`--catchup-trigger-ms`、`--catchup-stop-ms`、`--catchup-cooldown-ms`、`--catchup-low-dbfs`、`--catchup-emergency*`；结束汇总打印 追赶激活 / 低能量丢帧 / 兜底次数与丢帧数。关闭后回到 target-only（25 帧硬上限、无 headroom/catch-up 计数）。
- **`replay_arrivals`**：默认 preset N6 已含 catch-up；`C600`=N6/headroom 100，`C800`=N6 别名；`N0`–`N5` 与 `G0`–`G5` 保持 target-only。`--no-catchup` 给所有 entry 关闭、`--catchup` 保留兼容显式开启、`--catchup-headroom-ms` 覆盖软上限 headroom；`--config` 支持 `catchup/headroom/trigger/stop/confirm/cooldown/low_dbfs/emergency/emergency_excess/emergency_hold`。表格新增 catch-up 计数列，以及两列缓冲指标：`>target+100ms`（缓冲超过 target+100 ms 的累计时长）、`backlog max`（一次积压从首次 `buffered>target` 到回到 ≤target 的最长时长；`--verbose` 另列未回落数）。`G0` 仍可复现旧基线。
- 仍不提交真实语音 trace（`*.arrivals.csv` 已 gitignore）；日志/文档不写服务器地址或管理员码。


## 6a C1：控制连接 + UDP 媒体自动重连

- **阈值（`ycall_core::ReconnectPolicy` 默认）**：控制应用层 Ping 5 s，15 s 无任何服务端响应判控制断开；UDP/媒体 3 s 无有效下行起每秒行显示 `连接不稳（Ns 无下行）`（不重连），12 s 无任何 AEAD 有效下行（PONG/AUDIO）才重建媒体；真实 UDP/控制 IO 错误（如 10054）立即触发。
- **退避/预算**：第 1 次 1 s，之后 2/4/5/5… s，±20% 抖动；总预算 60 s。首次连接失败不自动重试；只有成功 Welcome 后才启用自动重连。重连期间 `Connection::send` 返回“正在重连，请稍后”；服务端 `End`（踢/封禁/被替换等）是终态，不重试；C1 阶段旧会话仍占用 UID 时的“已在另一客户端连接”拒绝会按旧规则重试。
- **通话行为**：`CallPhase::Reconnecting`；保持采集/播放设备与播放环运行（ticker 输出静音，不 flush 环）；保留 Opus 编码器与发送 seq/ts 单调性（断开期间抓帧只推进序号、不清零；重连时丢弃旧 pre-roll）；重连成功用新的 `Voice`/`VoiceEndpoint`/Noise NK/UDP 会话与 `Controls{true,true}`，丢弃旧 Mixer/jitter/RTT 状态并重新预热；仅 UDP 断时只重建媒体，不重连控制 WebSocket。
- **CLI**：`call` 新增 `--no-reconnect`、`--reconnect-timeout-ms N`（默认 60000）；启动打印重连参数；每秒行在 Reconnecting 时打印 `重连中（第 N 次，已 X s）`，Live 且 3 s 无下行追加 `连接不稳（Ns 无下行）`；UTC 事件 `reconnect_start` / `reconnect_ok` / `reconnect_giveup`；结束汇总重连次数/媒体重建/累计中断。客户端日志不输出服务器地址（启动行已脱敏）。
- **C1 尚未发送 `reconnect=true`**：`Challenge` 无该能力时 Auth 保持旧形状；S2 服务端接管与 C2 启用见后续步骤。
- **测试**：新增 `tests/call.rs` ignored（需 `YCALL_SERVER_BIN`，FakeAudio，不占声卡）：
  - `server_restart_reconnects_call_over_real_server`
  - `clean_control_drop_reconnects_call_over_real_server`
  - `udp_only_outage_rebuilds_media_without_control_reconnect`
  - `reconnect_gives_up_after_short_budget`
  以及 `ycall-core/tests/reconnect.rs::initial_connection_failure_is_not_retried`、重连策略/状态机/预滚单测。运行：`$env:YCALL_SERVER_BIN='<server.exe>'; cargo test -p ycall-voice --test call -- --ignored --nocapture reconnect`。


## 6a C2：客户端启用 S2 重连接管（能力协商）

- **能力协商**：`Connection` 重连握手读取 `Challenge.reconnect == true` 才在 `Auth` 附带 `reconnect: true`；S1/无能力服务端仍走 C1 旧形状（不发字段、旧会话残留时按旧规则重试）。本能力门控代码在 C1 已埋入，C2 在 S2 服务端上启用并验证。
- **接管时行为**：连接重建成功后若本次带 `reconnect` 标志，客户端**跳过初始 `Controls{send:false,receive:false}`**，以保留服务端继承的旧会话运行态（send/receive/priority/slot/频道/昵称等）；`VoiceCall` 随后的媒体重建仍会主动发送 `Voice`、新 Noise 握手与 `Controls{send:true,receive:true}`，并用新 `VoiceEndpoint`/UDP 会话重新预热 jitter/RTT/Mixer。旧控制连接收到 `End`（被替换）属预期，不再进入重试；普通重复登录（无 `reconnect` 标志）仍被服务端拒绝。
- **验证**：`tests/call.rs` 新增 ignored（需 S2 服务端 + `YCALL_SERVER_BIN`）：
  - `raw_connection_takeover_skips_initial_controls`：用 `FreezeRelay` 冻结并保持旧 TCP 打开（服务端仍保留旧会话），raw `Connection` 重连接管后快照仍为该 UID `send/receive=true`，证明未重发初始 `false/false`。
  - `reconnect_takeover_recovers_while_old_control_socket_remains_open`：同样冻结旧 TCP，`VoiceCall` 重新接管并回到 Live/新 RTT；`reconnect_total_ms < 6 s`，说明不是等 30 s 读超时后旧会话自然清理。
  另：C1 的 4 个重连测试在 S2 服务端二进制上继续通过；`voice_call_audio_mute_deafen_and_stop_over_real_server` 等既有真实服务端回归通过。
- **构建**：以 C2 源码 Release 重建 `call-5e.exe` 并同步两端（见交付记录）；不 push。


## 6a 收尾：catch-up 默认开启 / 启动入口合并

- **默认开启**：`CatchupConfig::default().enabled = true`（`DEFAULT_CATCHUP_ENABLED`）；默认 `JitterConfig`（N6）与 `call` 默认均开启 4a 追赶（headroom 300 → 800 ms 软上限）。`--no-catchup` / `catchup=off` 关闭；`--catchup` 保留兼容显式开启。`legacy_ewma_config`（G0）显式关闭；replay `N0`–`N5` 与 `G0`–`G5` 保持 target-only（catch-up 关）；`N6` 为默认且含 catch-up；`C600`=headroom 100；`C800` 保留为 N6 兼容别名。
- **`replay_arrivals`**：默认 N6 开启 catch-up；新增 `--no-catchup`（对所有 entry 关闭），`--catchup` 保留兼容，`--catchup-headroom-ms` 覆盖软上限；N0–N5/G0–G5 预设仍为 target-only。
- **启动入口**：`cloud-call.cmd` 作为唯一双击入口；`cloud-call.ps1` 默认不再传 `--catchup`，`-NoCatchup` 传 `--no-catchup`，旧 `-Catchup` 参数保留兼容。两端 `cloud-call-catchup.cmd` 已删除并并入 `cloud-call.cmd`；两端 `cloud-call.ps1` 一致。
- **测试/构建**：jitter/replay/call 默认值、presets 与 disabled 硬上限测试更新并通过；`call-5e.exe` Release 重建并同步两端（SHA-256 `F47B9DABDBEC3D24819410EEB4C6EC6B1394D0FFB5C1EA483DFBE2D182C6CDF9`）；启动冒烟确认默认 `catchup on（默认）`、`--no-catchup` 为 `catchup off（试验覆盖）`。


## 7a P0 离线基线 / P1 固定 FEC（2026-12-26）

当前分支 `feat/voice-fec`（从 6a `e6d38d7` 起）。P0/P1 以默认关闭合入；评审后已完成 P2 收尾与 P6：**固定 FEC hint20 现为默认开启**，`--no-fec` 明确关闭；P3/P4/P5 反馈/自适应/码率自适应已取消；100 ms 突发的当前行为与后续计划见“已知限制”。没有提交 WAV、trace 或真实录音；测试信号在内存生成。

- 测试台：`crates/ycall-voice/tests/fec_offline.rs`；运行 `cargo test -p ycall-voice --test fec_offline --offline -- --nocapture --test-threads=1`。
- 条件：48 kHz mono/20 ms，合成多谐波“语音类”信号 400 帧（8 s），逐帧编码（**不应用 VAD gate**，所以平均码率是连续发送的上界口径）；N6 默认 JitterConfig + catch-up 默认开，target=60 ms；无额外网络抖动；`VoiceEncoder` 保持 `Signal::Auto`、DTX 关闭。
- 随机丢包：5/10/15%，每档 3 个确定性 seed；首尾各保留 10 帧避免 end_grace 边界，中间独立丢包且**限制最大连续丢 3 帧**（4+ 连续丢由 100 ms burst 单列，见下）。实际平均丢包 4.42 / 9.33 / 14.00%。丢帧 `segSNR` 是活动语音帧相对**同编码配置的无丢包参考解码**的帧级 SNR（cap 40 dB）；`all_active_segSNR` 含所有活动帧（正常帧+恢复/隐藏帧）；`FEC_segSNR`/`PLC_segSNR` 分列。`payload_kbps` 是 Opus payload 字节/秒（不含 UDP/Noise 头）；目标 32 kbps、1 s 平均上限 40 kbps。LBRR% 为发送包中 `packet_has_lbrr` 命中比例。

### P0 无丢包验收（N6 + catch-up）

| 配置 | target min/median/max | late | overflow | fec_recovered | PLC | segSNR vs 源 | payload kbps | LBRR% | max_pkt | codec delay |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| FEC off 28k | 60/60/60 | 0 | 0 | 0 | 0 | 8.489 dB | 14.97 | 0% | 83 | 300 |
| FEC off 32k | 60/60/60 | 0 | 0 | 0 | 0 | 8.498 dB | 23.87 | 0% | 100 | 300 |
| FEC on 32k hint10 | 60/60/60 | 0 | 0 | 0 | 0 | 8.503 dB | 23.58 | 75% | 106 | 300 |
| FEC on 32k hint20 | 60/60/60 | 0 | 0 | 0 | 0 | 8.495 dB | 24.24 | 75% | 108 | 300 |
| FEC on 32k hint30 | 60/60/60 | 0 | 0 | 0 | 0 | 8.501 dB | 24.46 | 75% | 107 | 300 |

- 所有配置 target 序列逐 tick 完全相同；`late=0`、`overflow=0`、`fec_recovered=0`、`plc=0`；无丢包时 FEC 恢复必须为 0。
- 无丢包 segSNR 相对 FEC off 32k：hint10 **+0.005 dB**、hint20 **-0.003 dB**、hint30 **+0.003 dB**（均远小于 0.3 dB 门槛）；payload 分别 23.58 / 24.24 / 24.46 kbps，LBRR 均 75%，max pkt 106 / 108 / 107。**hint20 无丢包无可测质量下降**，评审据此选为默认。
- 说明：该合成信号的平均 payload 明显低于 32 kbps 目标（低复杂度/包络间隙下 libopus VBR 自行节省）；真实语音会更接近目标值，因此上限按 32k 目标 + 40k 1 s 平均保护执行。

### P0 随机丢包 × packet_loss_perc 扫描（32 kbps，`max-run≤3`）

| 丢包 | hint | FEC 恢复帧/seed | PLC 帧/seed | 恢复率 | lost segSNR | FEC segSNR | PLC segSNR | all_active segSNR | kbps | LBRR% |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 5% | FEC off32 | 0 | 17.7 | 0% | 6.60 dB | — | 6.60 dB | 31.61 dB | 23.87 | 0% |
| 4.42%（实际） | 5 | 12.3 | 5.3 | 69.8% | 21.77 dB | 22.77 dB | 3.24 dB | 37.38 dB | 23.37 | 75% |
| 5% | 10 | 12.3 | 5.3 | 69.8% | 22.94 dB | 24.01 dB | 3.28 dB | 37.55 dB | 23.58 | 75% |
| 5% | 15 | 12.3 | 5.3 | 69.8% | 23.73 dB | 24.83 dB | 3.32 dB | 37.80 dB | 23.88 | 75% |
| 5% | 20 | 12.3 | 5.3 | 69.8% | 25.28 dB | 26.47 dB | 3.30 dB | 38.00 dB | 24.24 | 75% |
| 5% | 30 | 12.3 | 5.3 | 69.8% | 25.58 dB | 26.79 dB | 3.26 dB | 38.16 dB | 24.46 | 75% |
| 10% | FEC off32 | 0 | 37.3 | 0% | 5.50 dB | — | 5.50 dB | 23.44 dB | 23.87 | 0% |
| 9.33%（实际） | 5 | 27.0 | 10.3 | 72.3% | 20.43 dB | 21.82 dB | 6.70 dB | 33.90 dB | 23.37 | 75% |
| 10% | 10 | 27.0 | 10.3 | 72.3% | 21.46 dB | 22.95 dB | 6.67 dB | 34.23 dB | 23.58 | 75% |
| 10% | 15 | 27.0 | 10.3 | 72.3% | 21.95 dB | 23.50 dB | 6.64 dB | 34.44 dB | 23.88 | 75% |
| 10% | 20 | 27.0 | 10.3 | 72.3% | 23.01 dB | 24.68 dB | 6.55 dB | 34.88 dB | 24.24 | 75% |
| 10% | 30 | 27.0 | 10.3 | 72.3% | 23.62 dB | 25.34 dB | 6.65 dB | 35.15 dB | 24.46 | 75% |
| 15% | FEC off32 | 0 | 56.0 | 0% | 4.81 dB | — | 4.81 dB | 20.77 dB | 23.87 | 0% |
| 14.00%（实际） | 5 | 36.0 | 20.0 | 64.3% | 18.87 dB | 20.91 dB | 6.38 dB | 32.00 dB | 23.37 | 75% |
| 15% | 10 | 36.0 | 20.0 | 64.3% | 19.73 dB | 21.92 dB | 6.37 dB | 32.35 dB | 23.58 | 75% |
| 15% | 15 | 36.0 | 20.0 | 64.3% | 20.31 dB | 22.59 dB | 6.31 dB | 32.56 dB | 23.88 | 75% |
| 15% | 20 | 36.0 | 20.0 | 64.3% | 21.30 dB | 23.75 dB | 6.28 dB | 33.11 dB | 24.24 | 75% |
| 15% | 30 | 36.0 | 20.0 | 64.3% | 21.90 dB | 24.44 dB | 6.39 dB | 33.29 dB | 24.46 | 75% |

- 各 loss 的 FEC 恢复/PLC 帧数在 hint 5–30 间相同：LBRR 命中包比例都是 75%，hint 主要改变 LBRR 强度和包字节；恢复率约 64–72%，其余是连续丢/下一包尚未到/无 LBRR 的 PLC。
- **匹配提示 vs 固定 10 的差距**（相对 `hint10`）：5% 丢包时 `hint5` 反而 **-1.18 dB**、少 0.21 kbps；10% 时相等；15% 丢包时 `hint15` **+0.57 dB**、多 0.29 kbps。即“恰好等于实测丢包率”的自适应在低丢包时不一定更好。
- 更高 hint（20/30）在全部丢包档均提高恢复质量：相对固定 10，5% 为 +2.34/+2.64 dB，10% 为 +1.55/+2.16 dB，15% 为 +1.57/+2.17 dB；代价仅 +0.66/+0.88 kbps、多 LBRR 强度。**评审决定：取消 P3/P4/P5（反馈/自适应/码率自适应），固定 hint 改为 20**；无丢包补测见上表（hint20 -0.003 dB，可接受）。
- FEC off 32k 的 PLC 仅 4.8–6.6 dB；FEC on 的 FEC 恢复帧 20–27 dB、PLC 帧 3–7 dB；整体活动帧 segSNR 相对 FEC off 提升约 5.8–6.7 dB（本合成信号/本丢包掩码口径）。

### P0 100 ms 成段丢包（重要发现）

当前默认 N6 + catch-up 下，**4 帧及以上连续丢失会被当作新语音段（warmup/seq-jump 重启）处理，不进入 PLC/FEC**：

- 5 帧连续丢失（100 ms，start=20/100/200/300，hint=10/20/30）：`played=395/400`、`fec_recovered=0`、`plc_frames=0`、`warmup_skipped=4`、`resync=0`、`new_segments=0`，即 5 帧被跳过（播放时长少 100 ms），没有隐藏/恢复。
- burst 长度曲线（FEC on32 hint20）：1 帧→FEC 1、PLC 0；2 帧→FEC 1、PLC 1；3 帧→FEC 1、PLC 2；**4/5/6/7/8 帧→FEC 0、PLC 0、warmup_skipped=4、播放帧数少对应帧数**。
- 诊断（**非默认配置**，仅评估 FEC 潜力）：把 `warmup_jump_frames` 设为 8 后，5 帧 burst 变为 `FEC=1、PLC=4`；但这也会把自然 VAD 的 80–140 ms 停顿从“新语音段”改成 PLC，不能未经评审直接改。
- 因此：**固定 FEC 只能改善 1–3 帧连续/随机丢包；对当前 N6 的 100 ms 突发没有实际收益**。
- **评审决定（2026-12-26）**：接受当前 N6 行为，**不修改 `warmup_jump_frames`，不做 burst 判定实验**；100 ms 级改善留到以后与“发送端说话开始标记”和成段丢包冗余方案一起考虑。本分支不改变 N6/catch-up 行为。

### 无丢包音质边界观察（非验收主信号）

210 Hz 纯音+包络（160 帧）是**调性压力信号，非语音验收信号**：FEC off 32k segSNR 22.12 dB；FEC on 32k hint10 为 18.89 dB（约 -3.23 dB），codec delay 297→289 samples（0.17 ms），payload 32.40→32.66 kbps。FEC 强制 SILK/LBRR 后纯音质量会变；语音类多谐波信号无丢包差 +0.00 dB（见上表）。若后续要覆盖音乐/纯音内容，需要另行决定 FEC 启用策略（例如仅语音/仅 VAD 活动）。不把它作为本轮语音验收门槛，但如实记录。

### P1：固定 FEC（P1 默认关；P6 已切默认开）

- `FecConfig`（`src/fec.rs`）：P1 默认 `enabled=false`、`fixed_loss_perc=10`；**P6 后默认 `enabled=true`、`fixed_loss_perc=20`**、`bitrate_bps=32_000`、`max_avg_bitrate_bps=40_000`；`--no-fec` 恢复 `enabled=false`/28k。
- `VoiceEncoder::apply_fec`：FEC on 时设 `bitrate=32k`、`inband_fec=true`、`packet_loss_perc=20`（默认）、`dtx=false`；`--no-fec` 设回 28k、`inband_fec=false`、loss=0、DTX 仍关。`VoiceEncoder::new()` 路径保持不变。
- CLI：`--fec`、`--no-fec`（P6 后默认开，`--no-fec` 关闭）、`--fec-loss-percent N`（0..=30，默认 20）；启动行打印 FEC 配置。
- 40 kbps 上限：`FecBudget` 以 1 s 窗口实测 Opus payload 字节/秒；超限时本次通话立即回退 FEC off / 28 kbps 并打印 `fec_budget_fallback`（UTC，不含地址）。预算单元测试覆盖未超限/超限/不足 1 s 窗口。
- 接收端：`next` 包需同 epoch 且序号连续（`next_rel+1`）；LBRR 存在才尝试 `decode_fec`；新增 `fec_attempted` / `fec_failed` 与累计 `fec_recovered` 一起进入 `JitterStats`/`MixerTotals`；失败回退 PLC。
- 每秒日志：`FEC 恢复 N/s（累计 M，尝试 K/s，失败 F）`；结束摘要含 FEC 恢复/尝试/失败；`--no-fec` 时 FEC 计数为 0。
- P2/P6 收尾与日志/启动器补测见下一节。


### P2/P6 收尾与已知限制（2026-12-26）

**P0 无丢包 hint 补测与默认 hint20：**

- 无丢包下 FEC on 32k hint10/20/30 相对 FEC off 32k 的 segSNR 差分别为 **+0.005 / -0.003 / +0.003 dB**（均 ≤0.3 dB）；payload 23.58 / 24.24 / 24.46 kbps；LBRR 均 75%；max pkt 106 / 108 / 107；target 60/60/60、late/overflow/plc/fec_recovered 均 0。
- **hint20 无丢包无可测质量下降**，评审确认默认固定 hint 为 **20**（不再做反馈自适应）。`--fec-loss-percent N` 仍可手工实验。

**P2 收尾：**

- 新增单测：`default_n6_catchup_single_and_double_loss_use_fec`（默认 N6 + catch-up 下 1/2 帧丢失的 FEC 恢复、attempted/failed、PLC、late/overflow、catch-up 计数）、`default_catchup_low_energy_drop_still_works_with_fec_enabled_packets`（catch-up 默认开 + FEC 开启包仍正常低能量丢帧）、`default_n6_catchup_four_or_more_frame_gap_is_a_new_segment_without_fec`（4/5/6 帧连丢锁定为跳过、不 PLC/FEC）、`epoch_switch_never_uses_the_previous_epoch_packet_for_fec`（跨 epoch 绝不复用旧 LBRR/旧包）。
- `next` 包同 epoch + 序号连续校验（`next_rel+1`）；`fec_attempted` / `fec_failed` 计数；失败回退 PLC。
- **1 s Opus payload kbps**：发送任务用同一个 1 s 窗口记录实际 Opus payload 字节/秒（含 FEC/LBRR、不含 UDP/Noise 头），写入 `CallStats.encoded_payload_bps`；每秒行新增 `Opus payload 1s X kbps`。P0 合成信号下 FEC on hint20 约 24.24 kbps（<40k），真实人声会更接近 32k 目标；超 40k 仍立即回退 FEC off/28k 并打印 `fec_budget_fallback`。既有 ignored 通话测试增加 payload 1 s 指标 >0 且 ≤40k 断言。
- 测试：Client 全量非 ignored **167 passed**；15 项 ignored 真服务端测试全过（`--test-threads=4`）；Clippy `-D warnings`、fmt 通过；`--fec`/`--no-fec` 启动冒烟通过。

**P6 默认开启：**

- `FecConfig::default()` 现为 `enabled=true`、`fixed_loss_perc=20`、`bitrate=32_000`、1 s 平均上限 `40_000`；`--no-fec` 恢复 FEC off/28k（`DEFAULT_FEC_ENABLED` 为 true，`DEFAULT_FEC_FIXED_LOSS_PERC=20`）。
- `cloud-call.ps1` 新增 `-NoFec`（传 `--no-fec`）；默认不传 FEC 参数即 FEC on hint20；`cloud-call.cmd` 仍是唯一双击入口，`%*` 透传 `-NoFec`；两端脚本一致。
- `call-5e.exe` 已用 Release 重建并同步两端（SHA-256 `AC6CAA8923940E690DA34CFC52B9BC626A733DD6056F268E7DD37309FEF5D801`，4,807,680 B）；启动冒烟：默认 `FEC 开 … packet_loss_perc=20% … 32 kbps … 1s 平均上限 40 kbps`；`--no-fec` 为 `FEC 关 … 28 kbps，无 LBRR`。

**已知限制（评审确认）：**

1. **100 ms / ≥4 帧连续丢包**：当前默认 N6 + catch-up 会把 ≥4 帧连续缺失（≥80 ms）视为新语音段（seq-jump/warmup 重启），**不进入 PLC/FEC**；100 ms 突发实测 `played=395/400`、`warmup_skipped=4`、`FEC=0`、`PLC=0`、跳过 5 帧。**原因**：N6 的 `warmup_jump_frames=5` 新语音段判定（seq 跳变 ≥5 帧会重新 anchor），而发送端 VAD 本来就会让静音段 seq 跳号，当前协议没有“说话开始”标记来区分 VAD 停顿与真实成段丢包；≥4 帧连丢（seq delta≥5）因此被归为新段而非缺帧隐藏，`end_grace` 后也走重启路径。**本分支不改 `warmup_jump_frames`、不做 burst 判定实验**；100 ms 级改善留待以后与“发送端说话开始标记”和成段丢包冗余方案一起设计。固定 FEC 目前只改善随机/1–3 帧连丢。
2. **反馈自适应取消**：P3/P4/P5 不做；不使用保留 FEEDBACK 类型 5，不改服务端/控制协议；固定 hint20。
3. **纯音/非语音边界**：FEC 可能强制 SILK/LBRR；210 Hz 纯音+包络无丢包 segSNR 从 FEC off32 的 22.12 dB 降到 FEC on32 的 18.89 dB（约 -3.23 dB，codec delay 297→289 samples）；语音类多谐波信号为 -0.003 dB。若以后需覆盖音乐/纯音，需另定启用策略。
4. **P0 口径**：合成语音类信号、未应用 VAD gate、仅 3 seed、随机 mask 限制最大连续 3 帧；payload 平均低于目标是人造信号/低复杂度所致，真机应由每秒 `Opus payload 1s` 确认；`all_active_segSNR` 为对同配置无丢包参考的 cap-40 dB 帧级值，不是 MOS。
5. 不提交 WAV/trace/真实录音；默认值切换后的 P6 仅客户端（Server/控制协议/数据格式/UID 未变）。

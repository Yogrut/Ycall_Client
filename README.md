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

环境：Windows x64、Rust 1.85+（edition 2024）。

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

`ycall-voice` 的集成测试需要真实的 `feat/voice-v2` 服务端，默认 `#[ignore]`，不会随普通 `cargo test` 运行。

```powershell
# 在 Ycall_Server 仓库（feat/voice-v2）构建
cargo build -p ycall-server

# 在本仓库
$env:YCALL_SERVER_BIN = "D:\SYStemFiles\文档\Git repository\Ycall-repos\Ycall_Server\target\debug\ycall-server.exe"
cargo test -p ycall-voice --test transport -- --ignored --nocapture
```

集成测试用临时数据库和随机端口启动服务端，两个客户端各自用临时身份登录、加入语音频道、完成 UDP 语音握手，然后检查 100 个合成帧的转发以及伪造/重放/超长包被拒后连接仍存活。

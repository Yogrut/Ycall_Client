//! `call chat ...` subcommands. These use the same `ycall-core` chat API as
//! GPUI will; no audio device or voice code is touched.
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use ycall_core::{
    AttachmentInfo, AttachmentUpload, Bookmark, ChatError, ChatHandle, ChatMessage, ChatOptions,
    ChatScope, ChatSnapshot, Command as WireCommand, Connection, DownloadTarget, Identity,
    MessageKey, ReconnectPolicy, Status, bookmark_options, platform,
};

const HELP: &str = "\
用法: call chat <子命令> [选项]

子命令:
  identity                 打印本机客户端 UID 与公钥（用于测试服务端 init-admin）
  limits                   查询当前频道聊天附件上限与有效权限
  send                     发送频道文字或服务器广播
      --scope channel|server  --text TEXT | --text-file PATH
  history                  拉取历史（最新页起向旧页翻）
      --scope channel|server  [--limit 1..100] [--pages N]
  watch                    连接并显示已有/实时消息及重连补齐
      [--scope both|channel|server] [--seconds N]
  upload                   上传聊天附件（不发布）
      --file PATH [--name NAME]
  publish                  发布已上传附件
      --id ID [--caption TEXT]
  thumbnail                下载附件缩略图
      --id ID --output PATH
  preview                  下载附件预览
      --id ID --output PATH
  download                 下载附件原图（保留原始字节）
      --id ID --output PATH

通用选项:
  --server HOST[:PORT]  --nickname NAME  [--data-dir DIR]  [--channel ID|NAME]
  [--json]  [--force]  [--confirm-new-servers]  [--trust-fingerprint FP]
  [--reset-pin UUID]  [--allow-insecure]  [--no-reconnect] [--reconnect-timeout-ms N]
密码参数本轮不提供；仅面向开放准入的测试服务器。
";

#[derive(Default)]
struct Args {
    command: String,
    server: Option<String>,
    nickname: Option<String>,
    data_dir: Option<PathBuf>,
    channel: Option<String>,
    scope: Option<String>,
    text: Option<String>,
    text_file: Option<PathBuf>,
    limit: Option<u16>,
    pages: Option<u32>,
    seconds: Option<u64>,
    file: Option<PathBuf>,
    name: Option<String>,
    id: Option<String>,
    caption: Option<String>,
    output: Option<PathBuf>,
    json: bool,
    force: bool,
    confirm_new_servers: bool,
    allow_insecure: bool,
    trust_fingerprint: Option<String>,
    reset_pin: Option<String>,
    no_reconnect: bool,
    reconnect_timeout_ms: Option<u64>,
    help: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    if args.is_empty() {
        parsed.help = true;
        return Ok(parsed);
    }
    if matches!(args[0].as_str(), "--help" | "-h" | "help") {
        parsed.help = true;
        return Ok(parsed);
    }
    parsed.command = args[0].clone();
    let mut index = 1;
    while index < args.len() {
        let flag = args[index].as_str();
        let take = |index: &mut usize| -> Result<String, String> {
            *index += 1;
            args.get(*index)
                .cloned()
                .ok_or_else(|| format!("{flag} 缺少参数值"))
        };
        match flag {
            "--help" | "-h" => parsed.help = true,
            "--json" => parsed.json = true,
            "--force" => parsed.force = true,
            "--confirm-new-servers" => parsed.confirm_new_servers = true,
            "--allow-insecure" => parsed.allow_insecure = true,
            "--no-reconnect" => parsed.no_reconnect = true,
            "--server" => parsed.server = Some(take(&mut index)?),
            "--nickname" => parsed.nickname = Some(take(&mut index)?),
            "--data-dir" => parsed.data_dir = Some(PathBuf::from(take(&mut index)?)),
            "--channel" => parsed.channel = Some(take(&mut index)?),
            "--scope" => parsed.scope = Some(take(&mut index)?),
            "--text" => parsed.text = Some(take(&mut index)?),
            "--text-file" => parsed.text_file = Some(PathBuf::from(take(&mut index)?)),
            "--limit" => {
                let value = take(&mut index)?;
                parsed.limit = Some(
                    value
                        .parse::<u16>()
                        .map_err(|_| format!("--limit 需为 1..100 的整数：{value}"))?,
                );
            }
            "--pages" => {
                let value = take(&mut index)?;
                parsed.pages = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("--pages 需为正整数：{value}"))?,
                );
            }
            "--seconds" => {
                let value = take(&mut index)?;
                parsed.seconds = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("--seconds 需为非负整数：{value}"))?,
                );
            }
            "--file" => parsed.file = Some(PathBuf::from(take(&mut index)?)),
            "--name" => parsed.name = Some(take(&mut index)?),
            "--id" => parsed.id = Some(take(&mut index)?),
            "--caption" => parsed.caption = Some(take(&mut index)?),
            "--output" => parsed.output = Some(PathBuf::from(take(&mut index)?)),
            "--trust-fingerprint" => parsed.trust_fingerprint = Some(take(&mut index)?),
            "--reset-pin" => parsed.reset_pin = Some(take(&mut index)?),
            "--reconnect-timeout-ms" => {
                let value = take(&mut index)?;
                parsed.reconnect_timeout_ms = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("--reconnect-timeout-ms 需为非负整数：{value}"))?,
                );
            }
            other => return Err(format!("未知参数 `{other}`\n\n{HELP}")),
        }
        index += 1;
    }
    Ok(parsed)
}

pub async fn run(args: &[String]) -> Result<(), String> {
    let parsed = parse(args)?;
    if parsed.help || parsed.command == "help" {
        print!("{HELP}");
        return Ok(());
    }
    match parsed.command.as_str() {
        "identity" => identity(&parsed),
        "limits" => limits(parsed).await,
        "send" => send(parsed).await,
        "history" => history(parsed).await,
        "watch" => watch(parsed).await,
        "upload" => upload(parsed).await,
        "publish" => publish(parsed).await,
        "thumbnail" => media(parsed, MediaKind::Thumbnail).await,
        "preview" => media(parsed, MediaKind::Preview).await,
        "download" => download(parsed).await,
        other => Err(format!("未知子命令 `{other}`\n\n{HELP}")),
    }
}

fn data_dir(args: &Args) -> PathBuf {
    args.data_dir
        .clone()
        .unwrap_or_else(super::default_data_dir)
}

fn identity(args: &Args) -> Result<(), String> {
    let directory = data_dir(args);
    let identity = Identity::load(&directory, platform())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "uid": identity.uid,
                "public_key": identity.public,
            }))
            .map_err(|error| error.to_string())?
        );
    } else {
        println!("UID: {}", identity.uid);
        println!("PUBLIC_KEY: {}", identity.public);
    }
    Ok(())
}

struct Session {
    connection: Connection,
    chat: ChatHandle,
    channel: String,
    _chat_history: bool,
}

async fn connect(args: &Args, options: ChatOptions) -> Result<Session, String> {
    let server = args
        .server
        .clone()
        .filter(|value| !value.trim().is_empty())
        .ok_or("缺少 --server")?;
    let nickname = args
        .nickname
        .clone()
        .filter(|value| !value.trim().is_empty())
        .ok_or("缺少 --nickname")?;
    if nickname.chars().count() > 64 {
        return Err("--nickname 最多 64 个字符".into());
    }
    let directory = data_dir(args);
    let bookmark = Bookmark {
        address: server,
        nickname,
        default_channel: args.channel.clone().unwrap_or_default(),
        ..Bookmark::default()
    };
    let mut options_wire = bookmark_options(&bookmark, platform())?;
    options_wire.allow_insecure = args.allow_insecure;
    options_wire.trust_fingerprint = args.trust_fingerprint.clone();
    options_wire.confirm_new_servers = args.confirm_new_servers;
    options_wire.reset_pin = args.reset_pin.clone();
    options_wire.trust_confirm = Some(super::console_trust_confirm());
    options_wire.trust_notice = Some(Arc::new(|cert: &ycall_core::tls::CertInfo| {
        eprintln!(
            "已记住服务器指纹 {}（服务器 {}）",
            cert.fingerprint, cert.server_id
        );
    }));
    let mut policy = ReconnectPolicy::default();
    if args.no_reconnect {
        policy.enabled = false;
    }
    if let Some(timeout) = args.reconnect_timeout_ms {
        policy.total_timeout_ms = timeout;
    }
    policy
        .validate()
        .map_err(|error| format!("重连参数无效：{error}"))?;
    let connection = Connection::start_with_policy(directory, options_wire, platform(), policy)?;
    let mut status = super::wait_status(&connection, "连接服务器", None, |status: &Status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await?;

    if let Some(requested) = args.channel.as_deref() {
        let snapshot = status
            .snapshot
            .as_ref()
            .expect("wait_status checked snapshot");
        let target = snapshot
            .channels
            .iter()
            .find(|channel| channel.id == requested || channel.name == requested)
            .ok_or_else(|| {
                let names: Vec<String> = snapshot
                    .channels
                    .iter()
                    .map(|channel| format!("{}（id={}）", channel.name, channel.id))
                    .collect();
                format!(
                    "找不到频道 `{requested}`；服务器上的频道: {}",
                    if names.is_empty() {
                        "（无）".to_owned()
                    } else {
                        names.join("、")
                    }
                )
            })?
            .id
            .clone();
        if status.channel_id() != target {
            connection.send(WireCommand::Join {
                channel: target.clone(),
                password: String::new(),
            })?;
            status = super::wait_status(
                &connection,
                "加入频道",
                Some(Duration::from_secs(10)),
                |status: &Status| status.channel_id() == target,
            )
            .await?;
        }
    }
    let channel = status.channel_id().to_owned();
    if channel.is_empty() {
        return Err("当前不在任何频道，无法确定聊天频道".into());
    }
    let chat = connection.chat_with_options(options);
    Ok(Session {
        connection,
        chat,
        channel,
        _chat_history: status.chat_history,
    })
}

async fn wait_history(chat: &ChatHandle, scope: ChatScope) -> Result<(), ChatError> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match chat.wait_loaded(scope).await {
            Ok(()) => return Ok(()),
            Err(ChatError::Busy(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

fn scope_name(scope: ChatScope) -> &'static str {
    match scope {
        ChatScope::Channel => "channel",
        ChatScope::Server => "server",
    }
}

fn parse_scope(value: Option<&str>, default: ChatScope) -> Result<ChatScope, String> {
    match value.unwrap_or(match default {
        ChatScope::Channel => "channel",
        ChatScope::Server => "server",
    }) {
        "channel" => Ok(ChatScope::Channel),
        "server" => Ok(ChatScope::Server),
        other => Err(format!("--scope 需为 channel 或 server：{other}")),
    }
}

fn escape_text(text: &str) -> String {
    text.replace('\r', "\\r").replace('\n', "\\n")
}

fn attachment_summary(attachment: &AttachmentInfo) -> String {
    format!(
        "附件[id={} name={} size={} kind={:?} mime={:?} size_px={:?}x{:?} thumb={}]",
        attachment.id,
        attachment.name,
        attachment.size,
        attachment.kind,
        attachment.mime,
        attachment.width,
        attachment.height,
        attachment
            .thumbnail
            .as_ref()
            .map(|thumb| format!("{}x{} {}", thumb.width, thumb.height, thumb.mime))
            .unwrap_or_else(|| "无".into())
    )
}

fn print_message(message: &ChatMessage, stream: &str, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({"stream": stream, "message": message})
        );
        return;
    }
    let seq = message
        .seq
        .map(|seq| seq.to_string())
        .unwrap_or_else(|| "local".into());
    let time = message
        .created_at
        .map(|time| time.to_string())
        .unwrap_or_else(|| "-".into());
    let mut line = format!(
        "[{stream}] seq={seq} time={time} {} ({}): {}",
        message.nickname,
        message.uid,
        escape_text(&message.text)
    );
    if let Some(attachment) = &message.attachment {
        line.push(' ');
        line.push_str(&attachment_summary(attachment));
    }
    println!("{line}");
}

async fn limits(args: Args) -> Result<(), String> {
    let session = connect(&args, ChatOptions::recommended()).await?;
    let limits = session
        .chat
        .attachment_limits()
        .await
        .map_err(|error| error.to_string())?;
    let snapshot = session.chat.snapshot();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "channel": session.channel,
                "limits": limits,
                "capabilities": snapshot.capabilities,
            }))
            .map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "频道: {}；附件上限: {} 字节；上传带宽: {} B/s；下载带宽: {} B/s",
            session.channel, limits.max_bytes, limits.upload_bps, limits.download_bps
        );
        println!(
            "权限: 频道文字={} 服务器广播={} 聊天附件={} 读取消息={}；历史能力={}",
            snapshot.capabilities.channel_text,
            snapshot.capabilities.server_text,
            snapshot.capabilities.attach_files,
            snapshot.capabilities.read_messages,
            snapshot.chat_history
        );
        if let Some(reason) = &snapshot.degraded_reason {
            println!("降级提示: {reason}");
        }
    }
    let _ = &session.connection;
    Ok(())
}

fn message_text(args: &Args) -> Result<String, String> {
    match (&args.text, &args.text_file) {
        (Some(_), Some(_)) => Err("--text 与 --text-file 只能二选一".into()),
        (None, None) => Err("缺少 --text 或 --text-file".into()),
        (Some(text), None) => Ok(text.clone()),
        (None, Some(path)) => {
            std::fs::read_to_string(path).map_err(|error| format!("无法读取 --text-file：{error}"))
        }
    }
}

async fn send(args: Args) -> Result<(), String> {
    let scope = parse_scope(args.scope.as_deref(), ChatScope::Channel)?;
    let text = message_text(&args)?;
    let session = connect(&args, ChatOptions::recommended()).await?;
    let receipt = match scope {
        ChatScope::Channel => session.chat.send_channel_text(&text).await,
        ChatScope::Server => session.chat.send_server_text(&text).await,
    }
    .map_err(|error| error.to_string())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "scope": scope_name(scope),
                "channel": if scope == ChatScope::Channel { Some(session.channel.clone()) } else { None },
                "seq": receipt.seq,
                "created_at": receipt.created_at,
            }))
            .map_err(|error| error.to_string())?
        );
    } else if let Some(seq) = receipt.seq {
        println!(
            "已发送 {:?} seq={seq} created_at={}",
            scope_name(scope),
            receipt.created_at.unwrap_or(0)
        );
    } else {
        println!("已发送 {:?}（旧服务端/无序号回执）", scope_name(scope));
    }
    let _ = &session.connection;
    Ok(())
}

async fn history(args: Args) -> Result<(), String> {
    let scope = parse_scope(args.scope.as_deref(), ChatScope::Channel)?;
    let limit = args.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err("--limit 需为 1–100".into());
    }
    let pages = args.pages.unwrap_or(1);
    if pages == 0 {
        return Err("--pages 需为正整数".into());
    }
    let session = connect(
        &args,
        ChatOptions {
            page_limit: limit,
            catch_up_max_pages: 20,
        },
    )
    .await?;
    let chat_history = session
        .connection
        .status_since(0)
        .is_some_and(|s| s.chat_history);
    if !chat_history {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "supported": false,
                    "reason": "此服务器不支持聊天记录（chat_history=false）",
                }))
                .map_err(|error| error.to_string())?
            );
        } else {
            eprintln!(
                "此服务器不支持聊天记录（chat_history=false），仅实时消息可用；附件功能已禁用。"
            );
        }
        return Ok(());
    }
    match wait_history(&session.chat, scope).await {
        Ok(()) => {}
        Err(ChatError::UnsupportedHistory) => {
            eprintln!(
                "此服务器不支持聊天记录（chat_history=false），仅实时消息可用；附件功能已禁用。"
            );
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    }
    for _ in 1..pages {
        let snapshot = session.chat.snapshot();
        if !timeline_snapshot(&snapshot, scope).has_older {
            break;
        }
        session
            .chat
            .load_older(scope)
            .await
            .map_err(|error| error.to_string())?;
    }
    let snapshot = session.chat.snapshot();
    let timeline = match scope {
        ChatScope::Channel => &snapshot.channel,
        ChatScope::Server => &snapshot.server,
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "supported": true,
                "scope": scope_name(scope),
                "channel": if scope == ChatScope::Channel { Some(session.channel.clone()) } else { None },
                "messages": timeline.messages.as_ref(),
                "has_older": timeline.has_older,
                "catch_up_truncated": timeline.catch_up_truncated,
                "gap_warning": timeline.gap_warning,
            }))
            .map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "历史 scope={} channel={} 共 {} 条（has_older={} truncated={}）",
            scope_name(scope),
            if scope == ChatScope::Channel {
                session.channel.as_str()
            } else {
                "-"
            },
            timeline.messages.len(),
            timeline.has_older,
            timeline.catch_up_truncated
        );
        for message in timeline.messages.iter() {
            print_message(message, scope_name(scope), false);
        }
    }
    let _ = &session.connection;
    Ok(())
}

fn timeline_snapshot(snapshot: &ChatSnapshot, scope: ChatScope) -> &ycall_core::TimelineState {
    match scope {
        ChatScope::Channel => &snapshot.channel,
        ChatScope::Server => &snapshot.server,
    }
}

async fn watch(args: Args) -> Result<(), String> {
    let scope_choice = args.scope.as_deref().unwrap_or("both");
    let scopes: Vec<ChatScope> = match scope_choice {
        "both" => vec![ChatScope::Channel, ChatScope::Server],
        "channel" => vec![ChatScope::Channel],
        "server" => vec![ChatScope::Server],
        other => return Err(format!("--scope 需为 both、channel 或 server：{other}")),
    };
    let session = connect(&args, ChatOptions::recommended()).await?;
    let chat_history = session
        .connection
        .status_since(0)
        .is_some_and(|s| s.chat_history);
    if !chat_history {
        eprintln!("此服务器不支持聊天记录（chat_history=false），仅显示实时消息；附件功能已禁用。");
    } else {
        let mut all_ok = true;
        for &scope in &scopes {
            if let Err(error) = wait_history(&session.chat, scope).await {
                match error {
                    ChatError::UnsupportedHistory => {
                        eprintln!(
                            "此服务器不支持聊天记录（chat_history=false），仅显示实时消息；附件功能已禁用。"
                        );
                    }
                    other => {
                        eprintln!(
                            "警告：{} 历史加载失败：{other}；仍会显示实时消息。",
                            scope_name(scope)
                        );
                        all_ok = false;
                    }
                }
            }
        }
        let _ = all_ok;
    }
    let mut seen: HashSet<(u8, MessageKey)> = HashSet::new();
    for &scope in &scopes {
        for message in timeline_snapshot(&session.chat.snapshot(), scope)
            .messages
            .iter()
        {
            print_message(message, scope_name(scope), args.json);
            seen.insert((scope as u8, message.key));
        }
    }
    let deadline = args
        .seconds
        .map(|seconds| Instant::now() + Duration::from_secs(seconds));
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut last_phase = session
        .connection
        .status_since(0)
        .map(|status| status.phase)
        .unwrap_or_default();
    let mut announced_truncation = false;
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let snapshot = session.chat.snapshot();
        for &scope in &scopes {
            let timeline = timeline_snapshot(&snapshot, scope);
            for message in timeline.messages.iter() {
                if seen.insert((scope as u8, message.key)) {
                    print_message(message, scope_name(scope), args.json);
                }
            }
            if timeline.catch_up_truncated && !announced_truncation {
                announced_truncation = true;
                eprintln!(
                    "提示：离线期间消息较多，重连补齐已重置为最新窗口（catch_up_truncated=true）；可继续用 history 向前翻页。"
                );
            }
        }
        if let Some(status) = session.connection.status_since(0)
            && status.phase != last_phase
        {
            match status.phase.as_str() {
                "reconnecting" => eprintln!("连接中断，正在重连…"),
                "connected" => eprintln!("已重新连接，正在补齐/显示实时消息…"),
                "disconnected" => {
                    eprintln!("连接已断开：{}", status.message);
                    break;
                }
                _ => {}
            }
            last_phase = status.phase;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = &mut ctrl_c => break,
        }
    }
    let _ = &session.connection;
    Ok(())
}

async fn publish(args: Args) -> Result<(), String> {
    let id = args.id.clone().ok_or("缺少 --id")?;
    let caption = args.caption.clone().unwrap_or_default();
    let session = connect(&args, ChatOptions::recommended()).await?;
    let receipt = session
        .chat
        .publish_attachment(&session.channel, &id, &caption)
        .await
        .map_err(|error| error.to_string())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "channel": session.channel,
                "attachment_id": id,
                "seq": receipt.seq,
                "created_at": receipt.created_at,
            }))
            .map_err(|error| error.to_string())?
        );
    } else if let Some(seq) = receipt.seq {
        println!(
            "已发布附件 {id} 到频道 {}：seq={seq} created_at={}",
            session.channel,
            receipt.created_at.unwrap_or(0)
        );
    } else {
        println!("已发布附件 {id} 到频道 {}", session.channel);
    }
    let _ = &session.connection;
    Ok(())
}

fn progress_line(progress: &ycall_core::UploadProgress) -> String {
    let phase = match progress.phase {
        ycall_core::TransferPhase::Checking => "检查限额",
        ycall_core::TransferPhase::Uploading => "上传中",
        ycall_core::TransferPhase::Downloading => "下载中",
        ycall_core::TransferPhase::Finalizing => "服务器处理中",
        ycall_core::TransferPhase::Done => "完成",
        ycall_core::TransferPhase::Cancelled => "已取消",
        ycall_core::TransferPhase::Failed => "失败",
    };
    let percent = progress
        .sent
        .saturating_mul(100)
        .checked_div(progress.total)
        .unwrap_or(0)
        .min(100);
    format!(
        "{phase} {}/{} 字节（{}%）",
        progress.sent, progress.total, percent
    )
}

fn progress_bucket(progress: &ycall_core::UploadProgress) -> u64 {
    progress
        .sent
        .saturating_mul(10)
        .checked_div(progress.total)
        .unwrap_or(0)
}

async fn upload(args: Args) -> Result<(), String> {
    let path = args.file.clone().ok_or("缺少 --file")?;
    let mut upload = AttachmentUpload::from_path(&path).map_err(|error| error.to_string())?;
    if let Some(name) = &args.name {
        upload = upload.with_name(name.clone());
    }
    let session = connect(&args, ChatOptions::recommended()).await?;
    let handle = session
        .chat
        .upload_attachment(upload)
        .await
        .map_err(|error| error.to_string())?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut last = (String::new(), 0u64);
    let result = loop {
        let progress = handle.progress();
        let line = progress_line(&progress);
        let bucket = progress_bucket(&progress);
        if (last.0.as_str(), last.1) != (line.as_str(), bucket)
            && !matches!(progress.phase, ycall_core::TransferPhase::Done)
        {
            eprintln!("{line}");
            last = (line, bucket);
        }
        tokio::select! {
            result = handle.finish() => break result,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = &mut ctrl_c => {
                eprintln!("正在取消上传…");
                handle.cancel();
                break handle.finish().await;
            }
        }
    };
    let uploaded = result.map_err(|error| error.to_string())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&uploaded).map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "已上传（尚未发布）: id={} name={} size={} kind={:?} mime={:?} size_px={:?}x{:?} thumbnail={}",
            uploaded.info.id,
            uploaded.info.name,
            uploaded.info.size,
            uploaded.info.kind,
            uploaded.info.mime,
            uploaded.info.width,
            uploaded.info.height,
            uploaded
                .info
                .thumbnail
                .as_ref()
                .map(|thumb| format!("{}x{} {}", thumb.width, thumb.height, thumb.mime))
                .unwrap_or_else(|| "无".into())
        );
        println!(
            "使用同一 --server/--nickname/--data-dir/--channel 执行 `call chat publish --id {} --caption \"…\"` 发布。",
            uploaded.info.id
        );
    }
    let _ = &session.connection;
    Ok(())
}

enum MediaKind {
    Thumbnail,
    Preview,
}

async fn media(args: Args, kind: MediaKind) -> Result<(), String> {
    let id = args.id.clone().ok_or("缺少 --id")?;
    let output = args.output.clone().ok_or("缺少 --output")?;
    let session = connect(&args, ChatOptions::recommended()).await?;
    let bytes = match kind {
        MediaKind::Thumbnail => session.chat.fetch_thumbnail(&session.channel, &id).await,
        MediaKind::Preview => session.chat.fetch_preview(&session.channel, &id).await,
    }
    .map_err(|error| error.to_string())?;
    write_output(&output, &bytes.bytes, args.force)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": output,
                "mime": bytes.mime,
                "bytes": bytes.bytes.len(),
            }))
            .map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "已保存{}: {}（{}，{} 字节）",
            match kind {
                MediaKind::Thumbnail => "缩略图",
                MediaKind::Preview => "预览",
            },
            output.display(),
            bytes.mime,
            bytes.bytes.len()
        );
    }
    let _ = &session.connection;
    Ok(())
}

async fn download(args: Args) -> Result<(), String> {
    let id = args.id.clone().ok_or("缺少 --id")?;
    let output = args.output.clone().ok_or("缺少 --output")?;
    let session = connect(&args, ChatOptions::recommended()).await?;
    let target = if args.force {
        DownloadTarget::overwrite(&output)
    } else {
        DownloadTarget::new(&output)
    };
    let handle = session
        .chat
        .download_attachment(&session.channel, &id, target)
        .await
        .map_err(|error| error.to_string())?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut last = (String::new(), 0u64);
    let result = loop {
        let progress = handle.progress();
        let line = progress_line(&progress);
        let bucket = progress_bucket(&progress);
        if (last.0.as_str(), last.1) != (line.as_str(), bucket)
            && !matches!(progress.phase, ycall_core::TransferPhase::Done)
        {
            eprintln!("{line}");
            last = (line, bucket);
        }
        tokio::select! {
            result = handle.finish() => break result,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = &mut ctrl_c => {
                eprintln!("正在取消下载…");
                handle.cancel();
                break handle.finish().await;
            }
        }
    };
    let saved = result.map_err(|error| error.to_string())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": saved.path,
                "size": saved.size,
            }))
            .map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "已下载原图: {}（{} 字节）",
            saved.path.display(),
            saved.size
        );
    }
    let _ = &session.connection;
    Ok(())
}

fn write_output(path: &std::path::Path, bytes: &[u8], force: bool) -> Result<(), String> {
    if path.exists() && !force {
        return Err(format!(
            "目标文件已存在：{}（如需覆盖请加 --force）",
            path.display()
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| format!("无法创建目录：{error}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("--output 路径无效")?;
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(".{file_name}.{}.{stamp}.part", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|error| format!("写入输出文件失败：{error}"))?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("保存输出文件失败：{error}"));
    }
    Ok(())
}

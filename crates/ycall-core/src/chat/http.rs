//! Pinned-certificate HTTP/1.1 transport for chat attachments.
//!
//! The TLS configuration is produced by [`crate::tls::client_config`]: TLS 1.3
//! only, SPKI pins from `server-certs.json` only, no system roots, no
//! resumption/early data and ALPN `http/1.1`. This module never writes a pin
//! file, never follows redirects and never sends `Origin`.
use super::ChatError;
use super::{
    TransferState,
    types::{
        AttachmentBytes, AttachmentInfo, AttachmentKind, AttachmentLimits, AttachmentUpload,
        DownloadTarget, DownloadedFile, ThumbnailInfo, TransferPhase,
    },
};
use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SMALL_RESPONSE_LIMIT: usize = 1024 * 1024;
const ERROR_BODY_LIMIT: usize = 64 * 1024;
const UPLOAD_CHUNK: usize = 16 * 1024;
pub(crate) const THUMBNAIL_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const PREVIEW_MAX_BYTES: usize = 16 * 1024 * 1024;

type HttpBody = UnsyncBoxBody<Bytes, std::io::Error>;

#[derive(Clone, Copy, Debug)]
pub(crate) enum HttpOperation {
    Limits,
    Upload,
    Ticket,
    Preview,
    Thumbnail,
    Download,
}

pub(crate) fn valid_session_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

#[derive(Clone)]
pub(crate) struct PinnedHttp {
    host: String,
    port: u16,
    authority: String,
    token: Zeroizing<String>,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl std::fmt::Debug for PinnedHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedHttp")
            .field("pinned", &self.tls.is_some())
            .finish()
    }
}

struct SendOptions<'a, 'h> {
    authorized: bool,
    extra_headers: &'a [(&'h str, String)],
    response_timeout: Duration,
}

impl PinnedHttp {
    pub(crate) fn new(
        directory: &Path,
        origin: &str,
        insecure: bool,
        server_id: &str,
        token: String,
    ) -> Result<Self, ChatError> {
        if !valid_session_token(&token) {
            return Err(ChatError::SessionUnavailable);
        }
        let url =
            url::Url::parse(origin).map_err(|_| ChatError::Protocol("服务器地址无效".into()))?;
        let scheme = url.scheme();
        if insecure {
            if scheme != "http" || !crate::is_loopback_origin(origin) {
                return Err(ChatError::Protocol("不安全的附件连接已拒绝".into()));
            }
        } else if scheme != "https" {
            return Err(ChatError::Protocol("附件请求只支持 HTTPS".into()));
        }
        if url.path() != "/" && !url.path().is_empty()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ChatError::Protocol("服务器地址无效".into()));
        }
        let host = match url.host() {
            Some(url::Host::Domain(domain)) => domain.to_owned(),
            Some(url::Host::Ipv4(ip)) => ip.to_string(),
            Some(url::Host::Ipv6(ip)) => ip.to_string(),
            None => return Err(ChatError::Protocol("服务器地址无效".into())),
        };
        let port = url
            .port_or_known_default()
            .ok_or_else(|| ChatError::Protocol("服务器端口无效".into()))?;
        let authority = url.authority().to_owned();
        let tls = if insecure {
            None
        } else {
            let pins = crate::tls::load_cert_pins(directory).map_err(|_| {
                ChatError::Tls("服务器证书 pin 存储无效，已拒绝附件请求，未修改信任记录".into())
            })?;
            if pins
                .get(server_id)
                .is_none_or(|fingerprints| fingerprints.is_empty())
            {
                return Err(ChatError::Tls(
                    "服务器尚未完成证书固定，已拒绝附件请求；请先完成控制连接".into(),
                ));
            }
            let observation =
                Arc::new(std::sync::Mutex::new(crate::tls::TlsObservation::default()));
            let config = crate::tls::client_config(pins, Some(server_id), observation)
                .map_err(ChatError::Tls)?;
            Some(config)
        };
        Ok(Self {
            host,
            port,
            authority,
            token: Zeroizing::new(token),
            tls,
        })
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        options: SendOptions<'_, '_>,
        body: HttpBody,
        cancel: &CancellationToken,
    ) -> Result<(StatusCode, HeaderMap, Incoming), ChatError> {
        let SendOptions {
            authorized,
            extra_headers,
            response_timeout,
        } = options;
        if !path.starts_with('/') || path.contains("://") {
            return Err(ChatError::Protocol("附件请求路径无效".into()));
        }
        let uri: http::Uri = path
            .parse()
            .map_err(|_| ChatError::Protocol("附件请求路径无效".into()))?;
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, &self.authority);
        if authorized {
            let value = format!("Bearer {}", self.token.as_str());
            builder = builder.header(header::AUTHORIZATION, value);
        }
        for (name, value) in extra_headers {
            builder = builder.header(*name, value);
        }
        let request = builder
            .body(body)
            .map_err(|_| ChatError::Protocol("附件请求构造失败".into()))?;

        let connection = async {
            let tcp = tokio::net::TcpStream::connect((self.host.as_str(), self.port))
                .await
                .map_err(|_| ChatError::Network("无法连接服务器，请检查网络后重试".into()))?;
            let _ = tcp.set_nodelay(true);
            match &self.tls {
                Some(config) => {
                    let server_name = rustls::pki_types::ServerName::try_from(self.host.clone())
                        .map_err(|_| ChatError::Tls("服务器名称无效".into()))?;
                    let tls = TlsConnector::from(config.clone())
                        .connect(server_name, tcp)
                        .await
                        .map_err(|_| {
                            ChatError::Tls(
                                "服务器证书校验失败，已拒绝附件请求，未修改信任记录".into(),
                            )
                        })?;
                    send_on_stream(tls, request, response_timeout, cancel).await
                }
                None => send_on_stream(tcp, request, response_timeout, cancel).await,
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(ChatError::Cancelled),
            result = timeout(CONNECT_TIMEOUT + HANDSHAKE_TIMEOUT, connection) => {
                result.map_err(|_| ChatError::Timeout)?
            }
        }
    }

    async fn request_json(
        &self,
        op: HttpOperation,
        method: Method,
        path: &str,
        extra_headers: &[(&str, String)],
        body: HttpBody,
        cancel: &CancellationToken,
    ) -> Result<Value, ChatError> {
        let (status, _headers, incoming) = self
            .send(
                method,
                path,
                SendOptions {
                    authorized: true,
                    extra_headers,
                    response_timeout: RESPONSE_TIMEOUT,
                },
                body,
                cancel,
            )
            .await?;
        if !status.is_success() {
            let message = read_error_message(incoming, cancel).await;
            return Err(map_http_error(status, message, op));
        }
        let bytes = read_limited(incoming, SMALL_RESPONSE_LIMIT, cancel).await?;
        serde_json::from_slice(&bytes).map_err(|_| ChatError::Protocol("服务器响应格式无效".into()))
    }

    pub(crate) async fn fetch_limits(
        &self,
        channel: &str,
        cancel: &CancellationToken,
    ) -> Result<AttachmentLimits, ChatError> {
        let path = format!("/api/ycall/attachments/{}", encode_segment(channel));
        let value = self
            .request_json(
                HttpOperation::Limits,
                Method::GET,
                &path,
                &[],
                empty_body(),
                cancel,
            )
            .await?;
        parse_limits(&value)
    }

    async fn fetch_bytes(
        &self,
        op: HttpOperation,
        path: &str,
        max: usize,
        cancel: &CancellationToken,
    ) -> Result<AttachmentBytes, ChatError> {
        let (status, headers, incoming) = self
            .send(
                Method::GET,
                path,
                SendOptions {
                    authorized: true,
                    extra_headers: &[],
                    response_timeout: RESPONSE_TIMEOUT,
                },
                empty_body(),
                cancel,
            )
            .await?;
        if !status.is_success() {
            let message = read_error_message(incoming, cancel).await;
            return Err(map_http_error(status, message, op));
        }
        if let Some(length) = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            && length > max as u64
        {
            return Err(ChatError::Protocol("服务器返回的图片内容过大".into()));
        }
        let bytes = read_limited(incoming, max, cancel).await?;
        let mime = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        Ok(AttachmentBytes { mime, bytes })
    }

    pub(crate) async fn fetch_thumbnail(
        &self,
        channel: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<AttachmentBytes, ChatError> {
        let path = format!(
            "/api/ycall/attachments/{}/{}/thumbnail",
            encode_segment(channel),
            encode_segment(id)
        );
        self.fetch_bytes(HttpOperation::Thumbnail, &path, THUMBNAIL_MAX_BYTES, cancel)
            .await
    }

    pub(crate) async fn fetch_preview(
        &self,
        channel: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<AttachmentBytes, ChatError> {
        let path = format!(
            "/api/ycall/attachments/{}/{}/preview",
            encode_segment(channel),
            encode_segment(id)
        );
        self.fetch_bytes(HttpOperation::Preview, &path, PREVIEW_MAX_BYTES, cancel)
            .await
    }

    pub(crate) async fn request_ticket(
        &self,
        channel: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<String, ChatError> {
        let path = format!(
            "/api/ycall/attachments/{}/{}/ticket",
            encode_segment(channel),
            encode_segment(id)
        );
        let value = self
            .request_json(
                HttpOperation::Ticket,
                Method::POST,
                &path,
                &[],
                empty_body(),
                cancel,
            )
            .await?;
        let raw = value
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ChatError::Protocol("服务器下载响应无效".into()))?;
        validate_ticket_path(raw)
    }

    pub(crate) async fn upload_attachment(
        &self,
        channel: &str,
        upload: AttachmentUpload,
        state: Arc<TransferState>,
        cancel: CancellationToken,
    ) -> Result<AttachmentInfo, ChatError> {
        validate_attachment_name(&upload.name)?;
        let name = upload.name.clone();
        let prepared = PreparedUpload::open(upload).await?;
        let total = prepared.len();
        state.set_total(total);
        state.set_phase(TransferPhase::Checking);
        let limits = self.fetch_limits(channel, &cancel).await?;
        if total > limits.max_bytes {
            return Err(ChatError::AttachmentTooLarge {
                limit: limits.max_bytes,
                actual: total,
                message: format!(
                    "附件超过大小上限（当前上限 {}，文件 {}），请上传到频道文件",
                    super::error::human_bytes(limits.max_bytes),
                    super::error::human_bytes(total)
                ),
            });
        }
        if cancel.is_cancelled() {
            return Err(state.cancel_error());
        }
        let reader = prepared.into_reader(state.clone(), cancel.clone());
        let body = upload_body(reader);
        let path = format!(
            "/api/ycall/attachments/{}/{}",
            encode_segment(channel),
            encode_segment(&name)
        );
        let headers = vec![
            ("content-length", total.to_string()),
            ("content-type", "application/octet-stream".to_owned()),
        ];
        let response = self
            .send(
                Method::PUT,
                &path,
                SendOptions {
                    authorized: true,
                    extra_headers: &headers,
                    response_timeout: UPLOAD_RESPONSE_TIMEOUT,
                },
                body,
                &cancel,
            )
            .await;
        let (status, _headers, incoming) = match response {
            Ok(response) => response,
            Err(_error) if cancel.is_cancelled() => return Err(state.cancel_error()),
            Err(ChatError::Cancelled) => {
                return Err(state.cancel_error());
            }
            Err(error) => return Err(error),
        };
        if !status.is_success() {
            let message = read_error_message(incoming, &cancel).await;
            return Err(map_http_error(status, message, HttpOperation::Upload));
        }
        let bytes = read_limited(incoming, SMALL_RESPONSE_LIMIT, &cancel).await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| ChatError::Protocol("服务器附件响应无效".into()))?;
        parse_attachment_info(&value)
    }

    pub(crate) async fn download_original(
        &self,
        channel: &str,
        id: &str,
        target: DownloadTarget,
        expected_size: Option<u64>,
        state: Arc<TransferState>,
        cancel: CancellationToken,
    ) -> Result<DownloadedFile, ChatError> {
        let ticket_path = self.request_ticket(channel, id, &cancel).await?;
        let (status, headers, incoming) = self
            .send(
                Method::GET,
                &ticket_path,
                SendOptions {
                    authorized: false,
                    extra_headers: &[],
                    response_timeout: RESPONSE_TIMEOUT,
                },
                empty_body(),
                &cancel,
            )
            .await?;
        if !status.is_success() {
            let message = read_error_message(incoming, &cancel).await;
            return Err(map_http_error(status, message, HttpOperation::Download));
        }
        if let Some(parent) = target.path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|_| ChatError::Io("无法创建下载目录".into()))?;
        }
        if target.path.is_dir() {
            return Err(ChatError::Io("目标路径是目录，无法保存文件".into()));
        }
        if target.path.exists() && !target.overwrite {
            return Err(ChatError::Io(
                "目标文件已存在；请指定其他路径或显式允许覆盖".into(),
            ));
        }
        let content_length = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let total = expected_size.or(content_length).unwrap_or(0);
        state.set_total(total);
        state.set_phase(TransferPhase::Downloading);

        let parent = target.path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = target
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download");
        let temp_path = parent.join(format!(".{file_name}.{:032x}.part", rand::random::<u128>()));
        let mut guard = TempPath::new(temp_path.clone());
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .await
            .map_err(|_| ChatError::Io("无法创建下载临时文件".into()))?;
        let result = async {
            let mut incoming = incoming;
            let mut written = 0u64;
            loop {
                if cancel.is_cancelled() {
                    return Err(state.cancel_error());
                }
                let frame = tokio::select! {
                    _ = cancel.cancelled() => return Err(state.cancel_error()),
                    result = timeout(BODY_IDLE_TIMEOUT, incoming.frame()) => result.map_err(|_| ChatError::Timeout)?,
                };
                let Some(frame) = frame else { break };
                let frame = frame.map_err(|_| ChatError::Network("下载中断，请重试".into()))?;
                let Ok(data) = frame.into_data() else { continue };
                written = written.saturating_add(data.len() as u64);
                if let Some(expected) = content_length
                    && written > expected
                {
                    return Err(ChatError::Protocol("下载内容长度与响应不一致".into()));
                }
                file.write_all(&data)
                    .await
                    .map_err(|_| ChatError::Io("写入下载文件失败".into()))?;
                state.add_sent(data.len() as u64);
            }
            file.flush()
                .await
                .map_err(|_| ChatError::Io("写入下载文件失败".into()))?;
            drop(file);
            if let Some(expected) = content_length
                && written != expected
            {
                return Err(ChatError::Io("下载不完整，请重试".into()));
            }
            if let Some(expected) = expected_size
                && written != expected
            {
                return Err(ChatError::Io("下载文件大小与附件元数据不一致".into()));
            }
            crate::fs::replace(&temp_path, &target.path)
                .map_err(|_| ChatError::Io("保存下载文件失败".into()))?;
            guard.disarm();
            Ok::<_, ChatError>(DownloadedFile {
                path: target.path.clone(),
                size: written,
            })
        }
        .await;
        match result {
            Ok(file) => {
                state.set_phase(TransferPhase::Done);
                Ok(file)
            }
            Err(error) => Err(error),
        }
    }
}

/// Validated upload source kept open while the HTTP request streams.
enum PreparedUpload {
    File { file: fs::File, size: u64 },
    Bytes { bytes: Arc<Vec<u8>>, size: u64 },
}

impl PreparedUpload {
    async fn open(upload: AttachmentUpload) -> Result<Self, ChatError> {
        match upload.source {
            super::types::UploadSource::Bytes(bytes) => Ok(Self::Bytes {
                size: bytes.len() as u64,
                bytes: Arc::new(bytes),
            }),
            super::types::UploadSource::Path(path) => {
                let metadata = fs::metadata(&path)
                    .await
                    .map_err(|_| ChatError::Io("无法读取本地文件".into()))?;
                if !metadata.is_file() {
                    return Err(ChatError::Io("只能上传普通文件".into()));
                }
                let size = metadata.len();
                let file = fs::File::open(&path)
                    .await
                    .map_err(|_| ChatError::Io("无法打开本地文件".into()))?;
                Ok(Self::File { file, size })
            }
        }
    }

    fn len(&self) -> u64 {
        match self {
            Self::File { size, .. } | Self::Bytes { size, .. } => *size,
        }
    }

    fn into_reader(self, state: Arc<TransferState>, cancel: CancellationToken) -> UploadReader {
        match self {
            Self::File { file, size } => UploadReader::File {
                file,
                total: size,
                read: 0,
                buffer: vec![0u8; UPLOAD_CHUNK],
                state,
                cancel,
            },
            Self::Bytes { bytes, .. } => UploadReader::Bytes {
                bytes,
                position: 0,
                state,
                cancel,
            },
        }
    }
}

enum UploadReader {
    File {
        file: fs::File,
        total: u64,
        read: u64,
        buffer: Vec<u8>,
        state: Arc<TransferState>,
        cancel: CancellationToken,
    },
    Bytes {
        bytes: Arc<Vec<u8>>,
        position: usize,
        state: Arc<TransferState>,
        cancel: CancellationToken,
    },
}

fn upload_body(reader: UploadReader) -> HttpBody {
    let stream = Box::pin(
        futures_util::stream::unfold(reader, |mut reader| async move {
        match &mut reader {
            UploadReader::Bytes {
                bytes,
                position,
                state,
                cancel,
            } => {
                if cancel.is_cancelled() {
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "cancelled",
                        )),
                        reader,
                    ));
                }
                if *position >= bytes.len() {
                    state.set_phase(TransferPhase::Finalizing);
                    return None;
                }
                let end = (*position + UPLOAD_CHUNK).min(bytes.len());
                let chunk = Bytes::copy_from_slice(&bytes[*position..end]);
                *position = end;
                state.add_sent(chunk.len() as u64);
                Some((Ok(chunk), reader))
            }
            UploadReader::File {
                file,
                total,
                read,
                buffer,
                state,
                cancel,
            } => {
                if cancel.is_cancelled() {
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "cancelled",
                        )),
                        reader,
                    ));
                }
                let n = tokio::select! {
                    _ = cancel.cancelled() => return Some((Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")), reader)),
                    result = file.read(buffer) => match result {
                        Ok(n) => n,
                        Err(error) => return Some((Err(error), reader)),
                    },
                };
                if n == 0 {
                    if *read != *total {
                        return Some((
                            Err(std::io::Error::other("local file changed during upload")),
                            reader,
                        ));
                    }
                    state.set_phase(TransferPhase::Finalizing);
                    return None;
                }
                *read = read.saturating_add(n as u64);
                let chunk = Bytes::copy_from_slice(&buffer[..n]);
                state.add_sent(n as u64);
                Some((Ok(chunk), reader))
            }
        }
        })
        .map(|result: Result<Bytes, std::io::Error>| {
            result.map(http_body::Frame::data)
        }),
    );
    StreamBody::new(stream).boxed_unsync()
}

async fn send_on_stream<S>(
    stream: S,
    request: Request<HttpBody>,
    response_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(StatusCode, HeaderMap, Incoming), ChatError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let handshake = timeout(
        HANDSHAKE_TIMEOUT,
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await
    .map_err(|_| ChatError::Timeout)?
    .map_err(|_| ChatError::Network("附件连接握手失败，请检查网络后重试".into()))?;
    let (mut sender, connection) = handshake;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ChatError::Cancelled),
        result = timeout(response_timeout, sender.send_request(request)) => {
            result.map_err(|_| ChatError::Timeout)?
        }
    };
    let response = match response {
        Ok(response) => response,
        Err(_) if cancel.is_cancelled() => return Err(ChatError::Cancelled),
        Err(_) => return Err(ChatError::Network("附件请求中断，请检查网络后重试".into())),
    };
    let (parts, body) = response.into_parts();
    Ok((parts.status, parts.headers, body))
}

fn empty_body() -> HttpBody {
    Full::new(Bytes::new())
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed_unsync()
}

async fn read_limited(
    mut body: Incoming,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ChatError> {
    let mut output = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(ChatError::Cancelled);
        }
        let frame = tokio::select! {
            _ = cancel.cancelled() => return Err(ChatError::Cancelled),
            result = timeout(BODY_IDLE_TIMEOUT, body.frame()) => result.map_err(|_| ChatError::Timeout)?,
        };
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|_| ChatError::Network("读取服务器响应失败".into()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if output.len().saturating_add(data.len()) > limit {
            return Err(ChatError::Protocol("服务器响应内容过大".into()));
        }
        output.extend_from_slice(&data);
    }
    Ok(output)
}

async fn read_error_message(body: Incoming, cancel: &CancellationToken) -> Option<String> {
    let bytes = read_limited(body, ERROR_BODY_LIMIT, cancel).await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(crate) fn map_http_error(
    status: StatusCode,
    message: Option<String>,
    op: HttpOperation,
) -> ChatError {
    let message = message
        .map(|message| message.trim().to_owned())
        .filter(|m| !m.is_empty());
    match status.as_u16() {
        401 if matches!(op, HttpOperation::Download) => {
            ChatError::NotFound(message.unwrap_or_else(|| "下载链接已失效，请重试".into()))
        }
        401 => ChatError::SessionExpired,
        403 => ChatError::Permission(message.unwrap_or_else(|| match op {
            HttpOperation::Upload | HttpOperation::Limits => {
                "没有发送附件的权限，请管理员授权".into()
            }
            _ => "没有读取此频道附件的权限".into(),
        })),
        404 => ChatError::NotFound(message.unwrap_or_else(|| match op {
            HttpOperation::Thumbnail => "缩略图不存在".into(),
            HttpOperation::Preview => "预览不存在".into(),
            _ => "附件不存在，可能已被清理".into(),
        })),
        413 => ChatError::AttachmentTooLarge {
            limit: 0,
            actual: 0,
            message: message
                .filter(|m| m.contains("请上传到频道文件"))
                .unwrap_or_else(|| "附件超过大小上限，请上传到频道文件".into()),
        },
        415 => ChatError::UnsupportedPreview,
        422 => ChatError::InvalidImage(message.unwrap_or_default()),
        429 => ChatError::RateLimited(message.unwrap_or_else(|| "请求过于频繁，请稍后再试".into())),
        507 => ChatError::StorageFull(
            message.unwrap_or_else(|| "服务器存储空间不足，文件未保存".into()),
        ),
        503 => ChatError::Busy(message.unwrap_or_else(|| "服务器暂时繁忙，请稍后重试".into())),
        _ if status.is_server_error() => ChatError::Server {
            status: Some(status.as_u16()),
            message: message.unwrap_or_else(|| "服务器内部错误，请稍后重试".into()),
        },
        _ => {
            if let Some(message) = message {
                match super::error::from_server_message(message.clone()) {
                    ChatError::Server { .. } => ChatError::Server {
                        status: Some(status.as_u16()),
                        message,
                    },
                    other => other,
                }
            } else {
                ChatError::Server {
                    status: Some(status.as_u16()),
                    message: format!("附件请求失败（HTTP {}）", status.as_u16()),
                }
            }
        }
    }
}

pub(crate) fn parse_limits(value: &Value) -> Result<AttachmentLimits, ChatError> {
    let limits = value
        .get("limits")
        .ok_or_else(|| ChatError::Protocol("服务器附件限额响应无效".into()))?;
    let get = |name: &str| -> Result<u64, ChatError> {
        limits
            .get(name)
            .and_then(Value::as_u64)
            .ok_or_else(|| ChatError::Protocol("服务器附件限额响应无效".into()))
    };
    Ok(AttachmentLimits {
        max_bytes: get("max_bytes")?,
        upload_bps: get("upload_bps")?,
        download_bps: get("download_bps")?,
    })
}

pub(crate) fn parse_attachment_info(value: &Value) -> Result<AttachmentInfo, ChatError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ChatError::Protocol("服务器附件元数据无效".into()))?
        .to_owned();
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ChatError::Protocol("服务器附件元数据无效".into()))?
        .to_owned();
    let size = value
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| ChatError::Protocol("服务器附件元数据无效".into()))?;
    let created = value.get("created").and_then(Value::as_i64);
    let kind = match value.get("kind").and_then(Value::as_str) {
        Some("image") => Some(AttachmentKind::Image),
        Some("video") => Some(AttachmentKind::Video),
        Some("file") => Some(AttachmentKind::File),
        _ => None,
    };
    let mime = value.get("mime").and_then(Value::as_str).map(str::to_owned);
    let width = value
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let height = value
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let thumbnail = value
        .get("thumbnail")
        .filter(|value| value.is_object())
        .map(|value| {
            Ok::<_, ChatError>(ThumbnailInfo {
                mime: value
                    .get("mime")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ChatError::Protocol("服务器缩略图元数据无效".into()))?
                    .to_owned(),
                width: value
                    .get("width")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| ChatError::Protocol("服务器缩略图元数据无效".into()))?,
                height: value
                    .get("height")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| ChatError::Protocol("服务器缩略图元数据无效".into()))?,
            })
        })
        .transpose()?;
    Ok(AttachmentInfo {
        id,
        name,
        size,
        created,
        kind,
        mime,
        width,
        height,
        thumbnail,
    })
}

pub(crate) fn validate_attachment_name(name: &str) -> Result<(), ChatError> {
    if name.trim().is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return Err(ChatError::Io(
            "文件名无效，不能包含路径，最多 255 字节".into(),
        ));
    }
    Ok(())
}

pub(crate) fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn validate_ticket_path(raw: &str) -> Result<String, ChatError> {
    let Some(token) = raw.strip_prefix("/api/ycall/file-download/") else {
        return Err(ChatError::Protocol("服务器下载路径无效".into()));
    };
    if token.is_empty()
        || token.len() > 128
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(ChatError::Protocol("服务器下载路径无效".into()));
    }
    Ok(format!("/api/ycall/file-download/{token}"))
}

struct TempPath {
    path: PathBuf,
    armed: bool,
}

impl TempPath {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn http_error_mapping_covers_status_and_operation_specific_messages() {
        let unauthorized_download =
            map_http_error(StatusCode::UNAUTHORIZED, None, HttpOperation::Download);
        assert!(matches!(
            unauthorized_download,
            ChatError::NotFound(ref message) if message.contains("下载链接已失效")
        ));
        let unauthorized_upload = map_http_error(
            StatusCode::UNAUTHORIZED,
            Some("会话失效".into()),
            HttpOperation::Upload,
        );
        assert!(matches!(unauthorized_upload, ChatError::SessionExpired));

        let forbidden_upload = map_http_error(StatusCode::FORBIDDEN, None, HttpOperation::Upload);
        assert!(matches!(
            forbidden_upload,
            ChatError::Permission(ref message) if message == "没有发送附件的权限，请管理员授权"
        ));
        let forbidden_limits = map_http_error(StatusCode::FORBIDDEN, None, HttpOperation::Limits);
        assert!(matches!(
            forbidden_limits,
            ChatError::Permission(ref message) if message == "没有发送附件的权限，请管理员授权"
        ));
        let forbidden_preview = map_http_error(StatusCode::FORBIDDEN, None, HttpOperation::Preview);
        assert!(matches!(
            forbidden_preview,
            ChatError::Permission(ref message) if message == "没有读取此频道附件的权限"
        ));

        let missing_thumbnail =
            map_http_error(StatusCode::NOT_FOUND, None, HttpOperation::Thumbnail);
        assert!(matches!(
            missing_thumbnail,
            ChatError::NotFound(ref message) if message == "缩略图不存在"
        ));
        let missing_preview = map_http_error(StatusCode::NOT_FOUND, None, HttpOperation::Preview);
        assert!(matches!(
            missing_preview,
            ChatError::NotFound(ref message) if message == "预览不存在"
        ));
        let missing_original = map_http_error(StatusCode::NOT_FOUND, None, HttpOperation::Download);
        assert!(matches!(
            missing_original,
            ChatError::NotFound(ref message) if message.contains("附件不存在")
        ));

        let too_large = map_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("文件太大".into()),
            HttpOperation::Upload,
        );
        match too_large {
            ChatError::AttachmentTooLarge {
                limit,
                actual,
                message,
            } => {
                assert_eq!((limit, actual), (0, 0));
                assert!(message.contains("请上传到频道文件"), "message={message}");
            }
            other => panic!("expected AttachmentTooLarge, got {other:?}"),
        }
        let too_large_with_hint = map_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("超过上限，请上传到频道文件".into()),
            HttpOperation::Upload,
        );
        assert!(matches!(
            too_large_with_hint,
            ChatError::AttachmentTooLarge { ref message, .. }
                if message == "超过上限，请上传到频道文件"
        ));

        assert!(matches!(
            map_http_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                None,
                HttpOperation::Preview
            ),
            ChatError::UnsupportedPreview
        ));
        assert!(matches!(
            map_http_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                Some("图片无法解析".into()),
                HttpOperation::Upload
            ),
            ChatError::InvalidImage(ref message) if message == "图片无法解析"
        ));
        assert!(matches!(
            map_http_error(StatusCode::TOO_MANY_REQUESTS, None, HttpOperation::Upload),
            ChatError::RateLimited(ref message) if message.contains("频繁")
        ));
        assert!(matches!(
            map_http_error(StatusCode::INSUFFICIENT_STORAGE, None, HttpOperation::Upload),
            ChatError::StorageFull(ref message) if message.contains("存储空间不足")
        ));
        assert!(matches!(
            map_http_error(StatusCode::SERVICE_UNAVAILABLE, None, HttpOperation::Upload),
            ChatError::Busy(ref message) if message.contains("繁忙")
        ));
        assert!(matches!(
            map_http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("内部错误".into()),
                HttpOperation::Download
            ),
            ChatError::Server {
                status: Some(500),
                ref message
            } if message == "内部错误"
        ));
        assert!(matches!(
            map_http_error(StatusCode::BAD_GATEWAY, None, HttpOperation::Download),
            ChatError::Server {
                status: Some(502),
                ref message
            } if message.contains("服务器内部错误")
        ));
    }

    #[test]
    fn limits_and_attachment_metadata_parsing_reject_invalid_payloads() {
        let limits = parse_limits(&json!({
            "limits": {"max_bytes": 1_048_576, "upload_bps": 0, "download_bps": 2_097_152}
        }))
        .unwrap();
        assert_eq!(
            limits,
            AttachmentLimits {
                max_bytes: 1_048_576,
                upload_bps: 0,
                download_bps: 2_097_152,
            }
        );
        for bad in [
            json!({}),
            json!({"limits": {}}),
            json!({"limits": {"max_bytes": -1, "upload_bps": 0, "download_bps": 0}}),
            json!({"limits": {"max_bytes": 1, "upload_bps": 0}}),
        ] {
            assert!(
                matches!(parse_limits(&bad), Err(ChatError::Protocol(_))),
                "payload should be rejected: {bad}"
            );
        }

        let info = parse_attachment_info(&json!({
            "id": "att_1",
            "name": "照片.png",
            "size": 123,
            "created": 1_800_000_000_000i64,
            "kind": "image",
            "mime": "image/png",
            "width": 640,
            "height": 480,
            "thumbnail": {"mime": "image/webp", "width": 160, "height": 120}
        }))
        .unwrap();
        assert_eq!(info.id, "att_1");
        assert_eq!(info.name, "照片.png");
        assert_eq!(info.size, 123);
        assert_eq!(info.kind, Some(AttachmentKind::Image));
        assert_eq!(info.mime.as_deref(), Some("image/png"));
        assert_eq!((info.width, info.height), (Some(640), Some(480)));
        let thumbnail = info.thumbnail.expect("thumbnail parsed");
        assert_eq!(
            (thumbnail.mime.as_str(), thumbnail.width, thumbnail.height),
            ("image/webp", 160, 120)
        );

        let minimal =
            parse_attachment_info(&json!({"id": "f", "name": "a.bin", "size": 0})).unwrap();
        assert_eq!(minimal.kind, None);
        assert_eq!(minimal.thumbnail, None);
        assert_eq!(minimal.created, None);

        for bad in [
            json!({"name": "a.bin", "size": 0}),
            json!({"id": "", "name": "a.bin", "size": 0}),
            json!({"id": "f", "name": "a.bin"}),
            json!({"id": "f", "name": "a.bin", "size": -1}),
            json!({"id": "f", "name": "a.bin", "size": 1, "thumbnail": {"mime": "image/webp"}}),
        ] {
            assert!(
                matches!(parse_attachment_info(&bad), Err(ChatError::Protocol(_))),
                "payload should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn attachment_names_and_url_segments_are_sanitized() {
        for good in ["a.txt", "报告 2026.pdf", "a", "a.b.c"] {
            assert!(
                validate_attachment_name(good).is_ok(),
                "name should be accepted: {good:?}"
            );
        }
        let max_name = "x".repeat(255);
        assert!(validate_attachment_name(&max_name).is_ok());
        let too_long = "x".repeat(256);
        for bad in [
            "",
            " ",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a\nb",
            "a\0b",
            too_long.as_str(),
        ] {
            assert!(
                matches!(validate_attachment_name(bad), Err(ChatError::Io(_))),
                "name should be rejected: {bad:?}"
            );
        }

        assert_eq!(encode_segment("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(encode_segment("a b/中.txt"), "a%20b%2F%E4%B8%AD.txt");
        assert_eq!(encode_segment("100%"), "100%25");
        assert_eq!(encode_segment(".."), "..");
    }

    #[test]
    fn download_ticket_paths_are_strictly_validated() {
        assert_eq!(
            validate_ticket_path("/api/ycall/file-download/abc_DEF-123").unwrap(),
            "/api/ycall/file-download/abc_DEF-123"
        );
        let too_long = format!("/api/ycall/file-download/{}", "a".repeat(129));
        for bad in [
            "",
            "/api/ycall/file-download/",
            "/api/ycall/file-download/a/b",
            "/api/ycall/file-download/..",
            "/api/ycall/file-download/a?x=1",
            "/api/ycall/file-download/%2e",
            "/api/ycall/file-download/a%2Fb",
            "https://example.test/api/ycall/file-download/a",
            "/api/ycall/file-download/a b",
            too_long.as_str(),
        ] {
            assert!(
                matches!(validate_ticket_path(bad), Err(ChatError::Protocol(_))),
                "ticket path should be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn session_tokens_are_printable_ascii_and_bounded() {
        assert!(valid_session_token("abc_DEF-123.~"));
        assert!(valid_session_token(&"a".repeat(256)));
        for bad in [
            "",
            "a b",
            "a\nb",
            "a\tb",
            "a\u{7f}b",
            "令牌",
            &"a".repeat(257),
        ] {
            assert!(
                !valid_session_token(bad),
                "token should be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn pinned_http_rejects_unsafe_origin_and_invalid_token_before_network() {
        let dir = std::env::temp_dir();
        let insecure_non_loopback = PinnedHttp::new(
            &dir,
            "http://192.0.2.10:8080",
            true,
            "server",
            "token".into(),
        )
        .unwrap_err();
        assert!(matches!(insecure_non_loopback, ChatError::Protocol(_)));

        let bad_token = PinnedHttp::new(
            &dir,
            "https://127.0.0.1:443",
            false,
            "server",
            "bad token".into(),
        )
        .unwrap_err();
        assert!(matches!(bad_token, ChatError::SessionUnavailable));
    }

    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::Instant;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    async fn read_request_head(stream: &mut TcpStream) -> Option<(String, String)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            if buffer.len() > 32 * 1024 {
                return None;
            }
        }
        let head = String::from_utf8_lossy(&buffer);
        let line = head.lines().next()?;
        let mut parts = line.split_whitespace();
        Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
    }

    async fn respond(
        stream: &mut TcpStream,
        status: &str,
        content_type: &str,
        body: &[u8],
    ) -> std::io::Result<()> {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await
    }

    async fn drain_until_close(stream: &mut TcpStream) {
        let mut buffer = [0u8; 4096];
        let _ = timeout(Duration::from_secs(10), async {
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
    }

    async fn start_upload_mock() -> (
        String,
        mpsc::UnboundedReceiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (put_tx, put_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let put_tx = put_tx.clone();
                tokio::spawn(async move {
                    let Some((method, path)) = read_request_head(&mut stream).await else {
                        return;
                    };
                    if method == "GET" && path == "/api/ycall/attachments/lobby" {
                        let _ = respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            br#"{"limits":{"max_bytes":1024,"upload_bps":0,"download_bps":0}}"#,
                        )
                        .await;
                    } else if method == "PUT" && path == "/api/ycall/attachments/lobby/cancel.bin" {
                        let _ = put_tx.send(());
                        // Keep the PUT open and drain whatever body arrives;
                        // the client must cancel without waiting for a reply.
                        drain_until_close(&mut stream).await;
                    } else {
                        let _ = respond(
                            &mut stream,
                            "404 Not Found",
                            "application/json",
                            br#"{"message":"not found"}"#,
                        )
                        .await;
                    }
                });
            }
        });
        (address, put_rx, task)
    }

    async fn start_download_mock() -> (
        String,
        mpsc::UnboundedReceiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (body_tx, body_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let body_tx = body_tx.clone();
                tokio::spawn(async move {
                    let Some((method, path)) = read_request_head(&mut stream).await else {
                        return;
                    };
                    if method == "POST" && path == "/api/ycall/attachments/lobby/att-id/ticket" {
                        let _ = respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            br#"{"path":"/api/ycall/file-download/tok"}"#,
                        )
                        .await;
                    } else if method == "GET" && path == "/api/ycall/file-download/tok" {
                        let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(head).await;
                        let _ = stream.write_all(&[7u8; 128]).await;
                        let _ = stream.flush().await;
                        let _ = body_tx.send(());
                        // Never complete the body; the test cancels here.
                        drain_until_close(&mut stream).await;
                    } else {
                        let _ = respond(
                            &mut stream,
                            "404 Not Found",
                            "application/json",
                            br#"{"message":"not found"}"#,
                        )
                        .await;
                    }
                });
            }
        });
        (address, body_rx, task)
    }

    #[tokio::test]
    async fn upload_precheck_avoids_put_and_cancel_aborts_in_flight_upload() {
        let (address, mut put_rx, server_task) = start_upload_mock().await;
        let http = PinnedHttp::new(
            &std::env::temp_dir(),
            &address,
            true,
            "mock-server",
            "session-token".into(),
        )
        .unwrap();

        // The server limit (1024) is enforced locally after the GET; no PUT
        // may reach the mock.
        let error = http
            .upload_attachment(
                "lobby",
                AttachmentUpload::from_bytes("oversize.bin", vec![1u8; 2048]),
                Arc::new(TransferState::new(0)),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ChatError::AttachmentTooLarge {
                    limit: 1024,
                    actual: 2048,
                    message
                } if message.contains("请上传到频道文件")
            ),
            "expected local AttachmentTooLarge, got {error:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            put_rx.try_recv().is_err(),
            "local precheck must not send PUT"
        );

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task_http = http.clone();
        let upload_task = tokio::spawn(async move {
            task_http
                .upload_attachment(
                    "lobby",
                    AttachmentUpload::from_bytes("cancel.bin", vec![2u8; 1024]),
                    Arc::new(TransferState::new(0)),
                    task_cancel,
                )
                .await
        });
        timeout(Duration::from_secs(5), put_rx.recv())
            .await
            .expect("PUT was not received by the mock server")
            .expect("mock server stopped before PUT");
        cancel.cancel();
        let result = timeout(Duration::from_secs(5), upload_task)
            .await
            .expect("canceled upload did not finish promptly")
            .expect("upload task panicked");
        let error = result.unwrap_err();
        assert!(
            matches!(error, ChatError::Cancelled),
            "expected Cancelled, got {error:?}"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn download_cancel_removes_temp_file_and_leaves_target_untouched() {
        let (address, mut body_rx, server_task) = start_download_mock().await;
        let http = PinnedHttp::new(
            &std::env::temp_dir(),
            &address,
            true,
            "mock-server",
            "session-token".into(),
        )
        .unwrap();
        let base = std::env::temp_dir().join(format!(
            "ycall-http-download-cancel-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("saved.bin");
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task_http = http.clone();
        let task_target = target.clone();
        let download_task = tokio::spawn(async move {
            task_http
                .download_original(
                    "lobby",
                    "att-id",
                    DownloadTarget::new(task_target),
                    Some(100_000),
                    Arc::new(TransferState::new(0)),
                    task_cancel,
                )
                .await
        });
        timeout(Duration::from_secs(5), body_rx.recv())
            .await
            .expect("download body did not start")
            .expect("mock server stopped before body");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let temp_created = std::fs::read_dir(&base)
                .map(|entries| {
                    entries.filter_map(Result::ok).any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".saved.bin.")
                    })
                })
                .unwrap_or(false);
            if temp_created {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "download temp file was not created"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let result = timeout(Duration::from_secs(5), download_task)
            .await
            .expect("canceled download did not finish promptly")
            .expect("download task panicked");
        let error = result.unwrap_err();
        assert!(
            matches!(error, ChatError::Cancelled),
            "expected Cancelled, got {error:?}"
        );
        assert!(
            !target.exists(),
            "target must not exist after a canceled download"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&base)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary download files must be cleaned up: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
        server_task.abort();
    }

    #[tokio::test]
    async fn thumbnail_and_preview_size_caps_are_enforced_from_response_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Some((method, path)) = read_request_head(&mut stream).await else {
                        return;
                    };
                    let declared = if method == "GET" && path.ends_with("/thumbnail") {
                        THUMBNAIL_MAX_BYTES + 1
                    } else if method == "GET" && path.ends_with("/preview") {
                        PREVIEW_MAX_BYTES + 1
                    } else {
                        let _ =
                            respond(&mut stream, "404 Not Found", "application/json", b"{}").await;
                        return;
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.flush().await;
                    // No body is sent: the declared size alone must trigger
                    // the client-side cap before it buffers anything.
                    drain_until_close(&mut stream).await;
                });
            }
        });
        let http = PinnedHttp::new(
            &std::env::temp_dir(),
            &address,
            true,
            "mock-server",
            "session-token".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let thumbnail = http
            .fetch_thumbnail("lobby", "att-id", &cancel)
            .await
            .unwrap_err();
        assert!(
            matches!(&thumbnail, ChatError::Protocol(message) if message.contains("图片内容过大")),
            "expected thumbnail cap error, got {thumbnail:?}"
        );
        let preview = http
            .fetch_preview("lobby", "att-id", &cancel)
            .await
            .unwrap_err();
        assert!(
            matches!(&preview, ChatError::Protocol(message) if message.contains("图片内容过大")),
            "expected preview cap error, got {preview:?}"
        );
        server_task.abort();
    }
}

//! Transport-neutral TLS trust for Ycall clients.
//!
//! This module deliberately depends only on rustls/x509/serde/standard
//! filesystem types — no HTTP or UI types — so the same pin verifier and
//! `server-certs.json` store can be shared by the WebSocket control client,
//! a future HTTPS file client, or a future QUIC transport (with its own ALPN
//! and rustls config wiring).
//!
//! Trust model: a certificate is accepted only when its SAN URI is
//! `urn:ycall:server:<uuid>` and its SPKI SHA-256 is present in the pin list
//! for that UUID. There is no system/webpki root store and no fallback. A UUID
//! with no pin yet is handled as an explicit first-use (TOFU) candidate by the
//! connection layer: the verifier records the presented certificate for a
//! prompt/preset check before Auth is sent, and only a confirmed identity is
//! persisted.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::FromDer;
use x509_parser::time::ASN1Time;

pub const SPKI_SHA256_LEN: usize = 43;
pub const MAX_CERT_PINS_BYTES: usize = 65_536;
pub const MAX_CERT_PINS_SERVERS: usize = 100;
pub const SERVER_SAN_URI_PREFIX: &str = "urn:ycall:server:";
/// How long an interactive first-use / re-confirmation prompt may wait. This
/// window is independent of the control connect and handshake timeouts.
pub const DEFAULT_TRUST_CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);
const CERT_PINS_FILE: &str = "server-certs.json";

pub type CertPins = BTreeMap<String, Vec<String>>;

/// A parsed server certificate identity. No certificate/PEM/key material is
/// retained or printed here; only the server UUID and SPKI fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertInfo {
    pub server_id: String,
    pub fingerprint: String,
}

/// The kind of identity change that requires explicit confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityChangeKind {
    FingerprintChanged,
    ServerIdChanged,
}

/// Why the client is asking the user to confirm a server identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustPromptKind {
    /// No complete trust record exists yet (only strict mode asks).
    ConfirmNewServer,
    /// A stored fingerprint or UUID differs; explicit confirmation is required
    /// regardless of strict mode or `--trust-fingerprint`.
    IdentityChange(IdentityChangeKind),
}

/// First-use / change information shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustPrompt {
    pub kind: TrustPromptKind,
    pub server_id: String,
    pub fingerprint: String,
    /// Existing SPKI pins being replaced (change), or already known pins for a
    /// known UUID on a new origin. Empty for a brand-new server. Always full,
    /// untruncated fingerprint strings.
    pub previous_fingerprints: Vec<String>,
    /// Old server UUID when the UUID changed; `None` otherwise.
    pub old_server_id: Option<String>,
}

/// A user-facing confirmation callback. It must display at least the
/// fingerprint and return `Ok(true)` only for explicit acceptance. Returning
/// `Ok(false)` cancels before Auth is sent. The confirmation window is bounded
/// independently by `Options::trust_confirm_timeout`; expiry counts as a
/// decline. A blocking callback is run off the control I/O thread.
pub type TrustConfirm = Arc<dyn Fn(&TrustPrompt) -> Result<bool, String> + Send + Sync>;

/// Called once after a new server/origin identity was remembered silently
/// (default first use, or a valid `--trust-fingerprint` preset). Interactive
/// strict/change confirmations do not emit this notice. The callback must not
/// block the control worker.
pub type TrustNotice = Arc<dyn Fn(&CertInfo) + Send + Sync>;

/// Why certificate verification refused a connection. Never contains an
/// address, PEM, or token; the connection layer renders this as a terminal
/// (non-retryable, non-prompting) error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsFailure {
    FingerprintChanged {
        server_id: String,
        old: Vec<String>,
        new: String,
    },
    ServerIdChanged {
        old_server_id: String,
        old: Vec<String>,
        new_server_id: String,
        new: String,
    },
    Invalid(String),
}

impl TlsFailure {
    pub fn message(&self) -> String {
        match self {
            Self::FingerprintChanged {
                server_id,
                old,
                new,
            } => format!(
                "服务器证书指纹已改变：旧 {} / 新 {}（服务器 {server_id}）；未自动替换 pin。",
                display_fingerprints(old),
                new
            ),
            Self::ServerIdChanged {
                old_server_id,
                old,
                new_server_id,
                new,
            } => format!(
                "服务器 UUID 已改变：旧 {old_server_id}（旧指纹：{}）/ 新 {new_server_id}（新指纹：{new}）；未自动替换 pin。",
                display_fingerprints(old)
            ),
            Self::Invalid(message) => format!("服务器 TLS 证书无效：{message}"),
        }
    }
}

fn display_fingerprints(values: &[String]) -> String {
    if values.is_empty() {
        "无已保存指纹".into()
    } else {
        values.join("、")
    }
}

#[derive(Clone, Debug, Default)]
pub struct TlsObservation {
    /// The structural certificate identity accepted for this handshake attempt.
    pub cert: Option<CertInfo>,
    /// Set when the verifier refused the certificate (pin/UUID/SAN/validity).
    pub failure: Option<TlsFailure>,
}

pub fn cert_pins_path(directory: &Path) -> PathBuf {
    directory.join(CERT_PINS_FILE)
}

fn canonical_server_id(server_id: &str) -> Result<String, String> {
    let parsed = Uuid::parse_str(server_id).map_err(|_| "服务器 UUID 无效".to_string())?;
    let canonical = parsed.to_string();
    if canonical != server_id {
        return Err("服务器 UUID 不是规范形式".into());
    }
    Ok(canonical)
}

pub fn validate_server_id(server_id: &str) -> Result<(), String> {
    canonical_server_id(server_id).map(|_| ())
}

pub fn is_valid_fingerprint(value: &str) -> bool {
    if value.len() != SPKI_SHA256_LEN || value.contains('=') {
        return false;
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(value) else {
        return false;
    };
    bytes.len() == 32 && URL_SAFE_NO_PAD.encode(bytes) == value
}

/// Parse and validate a server certificate. Checks the certificate encoding,
/// current validity window, exactly one SAN URI of the Ycall form with a
/// canonical UUID, and computes its SPKI SHA-256 (base64url, unpadded).
pub fn server_cert_info(cert_der: &[u8]) -> Result<CertInfo, String> {
    let (_, cert) =
        X509Certificate::from_der(cert_der).map_err(|_| "无法解析 X.509 证书".to_string())?;
    let now = ASN1Time::now().timestamp();
    let validity = cert.validity();
    if now < validity.not_before.timestamp() {
        return Err("证书尚未生效".into());
    }
    if now > validity.not_after.timestamp() {
        return Err("证书已过期".into());
    }
    let san = cert
        .subject_alternative_name()
        .map_err(|_| "证书 SAN 扩展无效".to_string())?
        .ok_or_else(|| "证书缺少 SAN URI".to_string())?;
    let names = &san.value.general_names;
    if names.len() != 1 {
        return Err("证书 SAN 必须且只能包含一个 Ycall 服务器 URI".into());
    }
    let GeneralName::URI(uri) = &names[0] else {
        return Err("证书 SAN 不是 URI".into());
    };
    let server_id = uri
        .strip_prefix(SERVER_SAN_URI_PREFIX)
        .ok_or_else(|| "证书 SAN 不是 urn:ycall:server:<uuid>".to_string())?;
    let server_id = canonical_server_id(server_id)?;
    let fingerprint = URL_SAFE_NO_PAD.encode(Sha256::digest(cert.public_key().raw));
    Ok(CertInfo {
        server_id,
        fingerprint,
    })
}

/// Parse a PEM certificate and return its server UUID + SPKI fingerprint.
/// Used by tooling/tests to precompute the value for `--trust-fingerprint`.
pub fn certificate_info_from_pem(cert_pem: &str) -> Result<CertInfo, String> {
    let (_, pem) =
        parse_x509_pem(cert_pem.as_bytes()).map_err(|_| "无法解析 PEM 证书".to_string())?;
    server_cert_info(&pem.contents)
}

fn validate_cert_pins(pins: &CertPins) -> Result<(), String> {
    if pins.len() > MAX_CERT_PINS_SERVERS {
        return Err(format!(
            "服务器证书 pin 记录超过 {MAX_CERT_PINS_SERVERS} 个服务器，已拒绝（原文件已保留）"
        ));
    }
    for (server_id, fingerprints) in pins {
        canonical_server_id(server_id)
            .map_err(|_| "服务器证书 pin 记录的 UUID 无效（原文件已保留）".to_string())?;
        if fingerprints.is_empty() {
            return Err("服务器证书 pin 记录包含空指纹列表（原文件已保留）".into());
        }
        for fingerprint in fingerprints {
            if !is_valid_fingerprint(fingerprint) {
                return Err("服务器证书 pin 记录包含无效指纹（原文件已保留）".into());
            }
        }
    }
    Ok(())
}

/// Read `server-certs.json` fail-closed. Missing file means no pins yet;
/// oversize/corrupt/invalid content is an error and the original file is left
/// untouched.
pub fn load_cert_pins(directory: &Path) -> Result<CertPins, String> {
    let path = cert_pins_path(directory);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("无法读取服务器证书 pin 记录：{error}")),
    };
    let mut bytes = Vec::new();
    file.take((MAX_CERT_PINS_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("无法读取服务器证书 pin 记录：{error}"))?;
    if bytes.len() > MAX_CERT_PINS_BYTES {
        return Err("服务器证书 pin 记录超过 64 KiB，已拒绝（原文件已保留）".into());
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "服务器证书 pin 记录损坏，已拒绝（原文件已保留）".to_string())?;
    if !value.is_object() {
        return Err("服务器证书 pin 记录格式无效，已拒绝（原文件已保留）".into());
    }
    let pins: CertPins = serde_json::from_value(value)
        .map_err(|_| "服务器证书 pin 记录格式无效，已拒绝（原文件已保留）".to_string())?;
    validate_cert_pins(&pins)?;
    Ok(pins)
}

fn save_cert_pins(directory: &Path, pins: &CertPins) -> Result<(), String> {
    validate_cert_pins(pins)?;
    let bytes = serde_json::to_vec(pins).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_CERT_PINS_BYTES {
        return Err("服务器证书 pin 记录超过 64 KiB，已拒绝（原文件已保留）".into());
    }
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let path = cert_pins_path(directory);
    let temporary = directory.join(format!("server-certs-{:032x}.tmp", rand::random::<u128>()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("无法创建服务器证书 pin 临时文件：{error}"))?;
    let written = file
        .write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| error.to_string());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("无法写入服务器证书 pin 记录：{error}"));
    }
    if let Err(error) = crate::fs::replace(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!(
            "无法替换服务器证书 pin 记录，原文件已保留：{error}"
        ));
    }
    Ok(())
}

/// Persist a newly confirmed SPKI for an un-pinned UUID. If the UUID already
/// has a pin list, the presented fingerprint must already be in it; ordinary
/// first-use/reconnect never rewrites or extends an existing list. An
/// explicitly accepted identity change uses [`replace_cert_pin`].
pub fn remember_cert_pin(
    directory: &Path,
    server_id: &str,
    fingerprint: &str,
) -> Result<(), String> {
    let server_id = canonical_server_id(server_id)?;
    if !is_valid_fingerprint(fingerprint) {
        return Err("服务器证书指纹格式无效".into());
    }
    let mut pins = load_cert_pins(directory)?;
    match pins.get_mut(&server_id) {
        Some(existing) => {
            if existing.iter().any(|value| value == fingerprint) {
                Ok(())
            } else {
                Err("服务器证书指纹与已保存 pin 不一致，拒绝覆盖".into())
            }
        }
        None => {
            if pins.len() >= MAX_CERT_PINS_SERVERS {
                return Err(format!(
                    "服务器证书 pin 记录已满（{MAX_CERT_PINS_SERVERS} 个服务器），无法保存；原文件已保留"
                ));
            }
            pins.insert(server_id, vec![fingerprint.to_owned()]);
            save_cert_pins(directory, &pins)
        }
    }
}

/// Replace one UUID's pin list with the explicitly confirmed fingerprint.
/// Only call after the user accepted a fingerprint/UUID change and a valid
/// Welcome was received. The JSON schema is unchanged and the write is atomic.
/// Other UUID records (including the old UUID on a UUID change) are preserved.
pub fn replace_cert_pin(
    directory: &Path,
    server_id: &str,
    fingerprint: &str,
) -> Result<(), String> {
    let server_id = canonical_server_id(server_id)?;
    if !is_valid_fingerprint(fingerprint) {
        return Err("服务器证书指纹格式无效".into());
    }
    let mut pins = load_cert_pins(directory)?;
    if !pins.contains_key(&server_id) && pins.len() >= MAX_CERT_PINS_SERVERS {
        return Err(format!(
            "服务器证书 pin 记录已满（{MAX_CERT_PINS_SERVERS} 个服务器），无法保存；原文件已保留"
        ));
    }
    pins.insert(server_id, vec![fingerprint.to_owned()]);
    save_cert_pins(directory, &pins)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetReport {
    pub cert_removed: bool,
    pub origins_removed: usize,
}

/// Explicit, local-only reset of one UUID's pins: removes its entries from
/// `server-certs.json` and any `server-pins.json` origin entries that point to
/// that UUID. Never called automatically from a network response.
pub fn reset_pin(directory: &Path, server_id: &str) -> Result<ResetReport, String> {
    let server_id = canonical_server_id(server_id)?;
    let mut certs = load_cert_pins(directory)?;
    let mut origins = crate::pins::load(directory)?;
    let cert_removed = certs.remove(&server_id).is_some();
    let before = origins.len();
    origins.retain(|_, value| !value.eq_ignore_ascii_case(&server_id));
    let origins_removed = before - origins.len();
    if !cert_removed && origins_removed == 0 {
        return Err("未找到该 UUID 的 pin 记录；未修改任何文件".into());
    }
    if cert_removed {
        save_cert_pins(directory, &certs)?;
    }
    if origins_removed > 0 {
        crate::pins::write(directory, &origins)?;
    }
    Ok(ResetReport {
        cert_removed,
        origins_removed,
    })
}

/// Custom verifier that trusts ONLY the supplied SPKI pins. `expected_server_id`
/// comes from the existing `origin -> UUID` pin (if any); a cert for another
/// UUID is rejected immediately. A UUID with no pin list is allowed through
/// provisionally so the connection layer can perform explicit first-use
/// confirmation before Auth; it is never persisted by this verifier.
pub struct PinVerifier {
    pins: CertPins,
    expected_server_id: Option<String>,
    observation: Arc<Mutex<TlsObservation>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl std::fmt::Debug for PinVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinVerifier")
            .field("expected_server_id", &self.expected_server_id)
            .field("pinned_servers", &self.pins.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl PinVerifier {
    pub fn new(
        pins: CertPins,
        expected_server_id: Option<String>,
        observation: Arc<Mutex<TlsObservation>>,
    ) -> Self {
        Self {
            pins,
            expected_server_id,
            observation,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        }
    }

    fn record(&self, failure: TlsFailure) -> String {
        let message = failure.message();
        let mut observation = self
            .observation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        observation.failure = Some(failure);
        message
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let cert = match server_cert_info(end_entity.as_ref()) {
            Ok(cert) => cert,
            Err(error) => {
                let message = self.record(TlsFailure::Invalid(error));
                return Err(RustlsError::General(message));
            }
        };
        {
            let mut observation = self
                .observation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            observation.cert = Some(cert.clone());
        }
        if let Some(expected) = &self.expected_server_id
            && expected != &cert.server_id
        {
            let old = self.pins.get(expected).cloned().unwrap_or_default();
            let message = self.record(TlsFailure::ServerIdChanged {
                old_server_id: expected.clone(),
                old,
                new_server_id: cert.server_id.clone(),
                new: cert.fingerprint.clone(),
            });
            return Err(RustlsError::General(message));
        }
        if let Some(old) = self.pins.get(&cert.server_id)
            && !old
                .iter()
                .any(|fingerprint| fingerprint == &cert.fingerprint)
        {
            let message = self.record(TlsFailure::FingerprintChanged {
                server_id: cert.server_id.clone(),
                old: old.clone(),
                new: cert.fingerprint.clone(),
            });
            return Err(RustlsError::General(message));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Err(RustlsError::General(
            "TLS 1.2 已禁用；Ycall 只接受 TLS 1.3".into(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build the TLS 1.3-only rustls client configuration used by WS (and reused by
/// future HTTP/QUIC transports with their own ALPN wiring). Session resumption
/// and early data are disabled; there is no root store, only `PinVerifier`.
pub fn client_config(
    pins: CertPins,
    expected_server_id: Option<&str>,
    observation: Arc<Mutex<TlsObservation>>,
) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinVerifier::new(
        pins,
        expected_server_id.map(str::to_owned),
        observation,
    ));
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| format!("TLS 版本配置失败：{error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    config.enable_early_data = false;
    Ok(Arc::new(config))
}

/// Old `server-pins.json` helper is in `pins.rs`; expose a read-only path
/// helper here for tests/tooling without changing that file's format.
pub fn origin_pins_path(directory: &Path) -> PathBuf {
    directory.join("server-pins.json")
}

//! A native device identity is created once, never on each connection. Windows
//! DPAPI binds its encrypted private scalar to the current OS user. Only public
//! key, UID and signatures cross the UI ABI; no private key enters settings JSON.
use crate::protection::KeyProtection;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

pub struct Identity {
    key: SigningKey,
    pub public: String,
    pub uid: String,
}
impl Identity {
    pub fn load(directory: &Path, protection: &dyn KeyProtection) -> Result<Self, String> {
        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        let path = directory.join("identity.dpapi");
        let key = match fs::File::open(&path) {
            Ok(file) => {
                let mut encrypted = Vec::new();
                file.take(16385)
                    .read_to_end(&mut encrypted)
                    .map_err(|e| e.to_string())?;
                if encrypted.len() > 16384 {
                    return Err("本地身份文件无效，原文件已保留".into());
                }
                let bytes = Zeroizing::new(protection.open(&encrypted)?);
                SigningKey::from_slice(&bytes).map_err(|_| "本地身份损坏，不会自动替换 UID")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = SigningKey::random(&mut rand::rngs::OsRng);
                let bytes = Zeroizing::new(key.to_bytes());
                let encrypted = protection.seal(&bytes[..])?;
                // A failed/partial first write must not be mistaken for a missing
                // identity on the next start; never silently mint a replacement.
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| e.to_string())?;
                file.write_all(&encrypted)
                    .and_then(|_| file.sync_all())
                    .map_err(|e| format!("无法保存身份，已停止连接：{e}"))?;
                key
            }
            Err(e) => return Err(format!("无法读取本地身份：{e}")),
        };
        let public = key.verifying_key().to_encoded_point(false);
        Ok(Self {
            public: STANDARD.encode(public.as_bytes()),
            uid: URL_SAFE_NO_PAD.encode(Sha256::digest(public.as_bytes())),
            key,
        })
    }
    pub fn sign(&self, server: &str, nonce: &str, audience: &str) -> String {
        // Same P-256/P1363 proof as the existing Web client; the audience is the
        // explicitly chosen endpoint, never an address supplied by a challenge.
        let signature: Signature = self
            .key
            .sign(format!("Ycall/auth/v1\n{server}\n{audience}\n{nonce}").as_bytes());
        STANDARD.encode(signature.to_bytes())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::protection::platform;

    #[test]
    fn device_uid_persists_and_corruption_never_replaces_it() {
        let directory =
            std::env::temp_dir().join(format!("ycall-native-identity-{}", rand::random::<u64>()));
        let first = Identity::load(&directory, platform()).unwrap();
        assert_eq!(
            first.uid,
            Identity::load(&directory, platform()).unwrap().uid
        );
        let encrypted = fs::read(directory.join("identity.dpapi")).unwrap();
        assert!(
            !encrypted
                .windows(32)
                .any(|bytes| bytes == &first.key.to_bytes()[..])
        );
        fs::write(directory.join("identity.dpapi"), b"broken").unwrap();
        assert!(Identity::load(&directory, platform()).is_err());
        assert_eq!(
            fs::read(directory.join("identity.dpapi")).unwrap(),
            b"broken"
        );
        fs::remove_dir_all(directory).unwrap();
    }
}

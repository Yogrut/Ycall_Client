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

    /// Sign a native-voice handshake hash for `Ycall/native/v2/<voice_id>`.
    pub fn sign_voice_handshake(
        &self,
        server: &str,
        handshake_hash_b64: &str,
        voice_id: &str,
    ) -> String {
        let audience = format!("Ycall/native/v2/{voice_id}");
        self.sign(server, handshake_hash_b64, &audience)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn device_uid_persists_and_corruption_never_replaces_it() {
        use crate::protection::platform;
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

    struct PlainProtection;
    impl KeyProtection for PlainProtection {
        fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
            Ok(plaintext.to_vec())
        }
        fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
            Ok(ciphertext.to_vec())
        }
    }

    /// The Server's `crates/server/src/identity.rs` rules, re-implemented for
    /// the test: "Ycall/auth/v1\\n{server}\\n{audience}\\n{nonce}", P-256 P1363
    /// signature, UID = URL_SAFE_NO_PAD(SHA-256(uncompressed 65-byte public key)).
    fn server_verify(
        public: &str,
        signature: &str,
        server: &str,
        nonce: &str,
        audience: &str,
    ) -> Result<String, String> {
        use p256::ecdsa::{VerifyingKey, signature::Verifier};
        let public = STANDARD
            .decode(public)
            .map_err(|_| "bad public key".to_owned())?;
        if public.len() != 65 || public[0] != 4 {
            return Err("bad public key".into());
        }
        let key = VerifyingKey::from_sec1_bytes(&public).map_err(|_| "bad public key")?;
        let signature = Signature::from_slice(
            &STANDARD
                .decode(signature)
                .map_err(|_| "bad signature".to_owned())?,
        )
        .map_err(|_| "bad signature")?;
        let message = format!("Ycall/auth/v1\n{server}\n{audience}\n{nonce}");
        key.verify(message.as_bytes(), &signature)
            .map_err(|_| "server verify failed".to_owned())?;
        Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(&public)))
    }

    #[test]
    fn voice_handshake_signature_passes_the_server_rules() {
        let directory =
            std::env::temp_dir().join(format!("ycall-voice-sign-{}", rand::random::<u64>()));
        let identity = Identity::load(&directory, &PlainProtection).unwrap();
        let server = "server-id-1";
        let hash = STANDARD.encode(Sha256::digest(b"handshake transcript"));
        let voice = "voice-1";
        let signature = identity.sign_voice_handshake(server, &hash, voice);
        assert_eq!(STANDARD.decode(&signature).unwrap().len(), 64);

        let audience = format!("Ycall/native/v2/{voice}");
        let uid = server_verify(&identity.public, &signature, server, &hash, &audience).unwrap();
        assert_eq!(uid, identity.uid);

        assert!(
            server_verify(
                &identity.public,
                &signature,
                server,
                &hash,
                "Ycall/native/v2/other-voice"
            )
            .is_err()
        );
        assert!(
            server_verify(
                &identity.public,
                &signature,
                "other-server",
                &hash,
                &audience
            )
            .is_err()
        );
        let mut changed = STANDARD.decode(&hash).unwrap();
        changed[0] ^= 1;
        let changed = STANDARD.encode(changed);
        assert!(server_verify(&identity.public, &signature, server, &changed, &audience).is_err());
        assert!(
            server_verify(
                &identity.public,
                &signature,
                server,
                &hash,
                &format!("Ycall/native/v1/{voice}")
            )
            .is_err()
        );

        fs::remove_dir_all(directory).unwrap();
    }
}

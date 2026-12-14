//! A native device identity is created once, never on each connection. Windows
//! DPAPI binds its encrypted private scalar to the current OS user. Only public
//! key, UID and signatures cross the UI ABI; no private key enters settings JSON.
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
    pub fn load(directory: &Path) -> Result<Self, String> {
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
                let bytes = Zeroizing::new(protect(&encrypted, false)?);
                SigningKey::from_slice(&bytes).map_err(|_| "本地身份损坏，不会自动替换 UID")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = SigningKey::random(&mut rand::rngs::OsRng);
                let bytes = Zeroizing::new(key.to_bytes());
                let encrypted = protect(&bytes[..], true)?;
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

#[cfg(windows)]
pub(crate) fn protect(input: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let source = Blob {
        len: u32::try_from(input.len()).map_err(|_| "身份文件过大")?,
        data: input.as_ptr().cast_mut(),
    };
    let mut target = Blob {
        len: 0,
        data: std::ptr::null_mut(),
    };
    // DPAPI borrows source only for the synchronous call. UI is forbidden, no
    // machine-wide flag is used. Its allocated output must be freed by LocalFree.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &source,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
                &mut target,
            )
        } else {
            CryptUnprotectData(
                &source,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
                &mut target,
            )
        }
    };
    if ok == 0 {
        return Err(format!(
            "无法解锁或保存本机身份：{}",
            std::io::Error::last_os_error()
        ));
    }
    // Success guarantees a valid DPAPI-owned buffer of target.len bytes. Copy
    // before freeing; erase the decrypted native allocation before release.
    let output = unsafe { std::slice::from_raw_parts(target.data, target.len as usize).to_vec() };
    unsafe {
        if !encrypt {
            for i in 0..target.len as usize {
                std::ptr::write_volatile(target.data.add(i), 0);
            }
        }
        LocalFree(target.data.cast());
    }
    Ok(output)
}
#[cfg(not(windows))]
pub(crate) fn protect(_: &[u8], _: bool) -> Result<Vec<u8>, String> {
    Err("此客户端身份存储只支持 Windows".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn device_uid_persists_and_corruption_never_replaces_it() {
        let directory =
            std::env::temp_dir().join(format!("ycall-native-identity-{}", rand::random::<u64>()));
        let first = Identity::load(&directory).unwrap();
        assert_eq!(first.uid, Identity::load(&directory).unwrap().uid);
        let encrypted = fs::read(directory.join("identity.dpapi")).unwrap();
        assert!(
            !encrypted
                .windows(32)
                .any(|bytes| bytes == &first.key.to_bytes()[..])
        );
        fs::write(directory.join("identity.dpapi"), b"broken").unwrap();
        assert!(Identity::load(&directory).is_err());
        assert_eq!(
            fs::read(directory.join("identity.dpapi")).unwrap(),
            b"broken"
        );
        fs::remove_dir_all(directory).unwrap();
    }
}

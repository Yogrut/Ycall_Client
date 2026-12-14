//! Protection of secrets at rest. Only Windows DPAPI is implemented today; the
//! trait keeps identity and bookmark passwords behind one interface.

pub trait KeyProtection: Send + Sync {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String>;
    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String>;
}

#[cfg(windows)]
pub struct WindowsDpapi;

#[cfg(windows)]
impl KeyProtection for WindowsDpapi {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi(plaintext, true)
    }
    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi(ciphertext, false)
    }
}

#[cfg(windows)]
fn dpapi(input: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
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
struct Unsupported;

#[cfg(not(windows))]
impl KeyProtection for Unsupported {
    fn seal(&self, _: &[u8]) -> Result<Vec<u8>, String> {
        Err("此客户端身份存储只支持 Windows".into())
    }
    fn open(&self, _: &[u8]) -> Result<Vec<u8>, String> {
        Err("此客户端身份存储只支持 Windows".into())
    }
}

#[cfg(windows)]
pub fn platform() -> &'static dyn KeyProtection {
    static INSTANCE: WindowsDpapi = WindowsDpapi;
    &INSTANCE
}

#[cfg(not(windows))]
pub fn platform() -> &'static dyn KeyProtection {
    static INSTANCE: Unsupported = Unsupported;
    &INSTANCE
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn dpapi_seal_open_roundtrip() {
        let protection = platform();
        let sealed = protection.seal(b"sealed secret").unwrap();
        assert_ne!(sealed, b"sealed secret");
        assert_eq!(protection.open(&sealed).unwrap(), b"sealed secret");
    }
}

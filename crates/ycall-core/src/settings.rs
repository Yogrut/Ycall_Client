//! Local settings and bookmarks. `settings.json` keeps the `bookmarks` array and
//! every unknown top-level key; the file format and path are frozen.
use crate::{Options, fs, identity};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::path::Path;
use zeroize::Zeroizing;

pub fn bookmark_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Encrypt the two optional passwords exactly as before: base64(DPAPI(JSON([p, c]))).
pub fn credentials(password: &str, channel_password: &str) -> Result<String, String> {
    let bytes = Zeroizing::new(
        serde_json::to_vec(&[password, channel_password]).map_err(|err| err.to_string())?,
    );
    Ok(STANDARD.encode(identity::protect(&bytes, true)?))
}

pub fn load_bookmarks(directory: &Path) -> (Vec<Value>, String) {
    match std::fs::read(directory.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(settings) => (
                settings["bookmarks"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
                String::new(),
            ),
            Err(err) => (vec![], format!("无法读取书签：{err}")),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (vec![], String::new()),
        Err(err) => (vec![], format!("无法读取书签：{err}")),
    }
}

pub fn save_bookmark(directory: &Path, bookmark: Value) -> Result<Vec<Value>, String> {
    let path = directory.join("settings.json");
    let mut settings: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| err.to_string())?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err.to_string()),
    };
    let settings_map = settings.as_object_mut().ok_or("客户端设置格式无效")?;
    let bookmarks = settings_map.entry("bookmarks").or_insert_with(|| json!([]));
    let bookmarks = bookmarks.as_array_mut().ok_or("书签设置格式无效")?;
    bookmarks.push(bookmark);
    let bookmarks = bookmarks.clone();
    std::fs::create_dir_all(directory).map_err(|err| err.to_string())?;
    let temporary = directory.join(format!("settings-{:032x}.tmp", rand::random::<u128>()));
    let bytes = serde_json::to_vec(&settings).map_err(|err| err.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|err| err.to_string())?;
    if let Err(error) = fs::replace(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(bookmarks)
}

pub fn bookmark_options(bookmark: &Value) -> Result<Options, String> {
    let field = |key: &str| bookmark[key].as_str().unwrap_or_default().to_owned();
    let credentials = field("credentials");
    let passwords: [String; 2] = if credentials.is_empty() {
        Default::default()
    } else {
        let encrypted = STANDARD
            .decode(&credentials)
            .map_err(|_| "书签密码格式无效")?;
        let plaintext = Zeroizing::new(identity::protect(&encrypted, false)?);
        serde_json::from_slice(&plaintext).map_err(|_| "书签密码格式无效")?
    };
    let [password, channel_password] = passwords;
    Ok(Options {
        address: field("address"),
        nickname: field("nickname"),
        default_channel: field("default_channel"),
        password,
        channel_password,
    })
}

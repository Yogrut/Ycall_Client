//! Local settings and bookmarks. `settings.json` keeps the `bookmarks` array and
//! every unknown top-level key; the file format and path are frozen.
use crate::{Options, fs, protection::KeyProtection};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use zeroize::Zeroizing;

/// One entry of `settings.json`'s `bookmarks` array. Field names and order match
/// the file format; missing fields read as empty strings like before.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bookmark {
    #[serde(default, deserialize_with = "string_or_empty")]
    pub id: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub name: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub address: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub nickname: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub default_channel: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub credentials: String,
}

/// Old `field()` treated every non-string value (notably `null`) as empty.
fn string_or_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default())
}

pub fn bookmark_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Encrypt the two optional passwords exactly as before: base64(DPAPI(JSON([p, c]))).
pub fn credentials(
    protection: &dyn KeyProtection,
    password: &str,
    channel_password: &str,
) -> Result<String, String> {
    let bytes = Zeroizing::new(
        serde_json::to_vec(&[password, channel_password]).map_err(|err| err.to_string())?,
    );
    Ok(STANDARD.encode(protection.seal(&bytes)?))
}

pub fn load_bookmarks(directory: &Path) -> (Vec<Bookmark>, String) {
    match std::fs::read(directory.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(settings) => {
                let array = settings["bookmarks"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mut bookmarks = Vec::with_capacity(array.len());
                let mut skipped = 0usize;
                for value in array {
                    match serde_json::from_value::<Bookmark>(value) {
                        Ok(bookmark) => bookmarks.push(bookmark),
                        Err(_) => skipped += 1,
                    }
                }
                let notice = if skipped == 0 {
                    String::new()
                } else {
                    format!("有 {skipped} 条书签无法读取，已跳过")
                };
                (bookmarks, notice)
            }
            Err(err) => (vec![], format!("无法读取书签：{err}")),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (vec![], String::new()),
        Err(err) => (vec![], format!("无法读取书签：{err}")),
    }
}

pub fn save_bookmark(directory: &Path, bookmark: Bookmark) -> Result<Vec<Bookmark>, String> {
    let path = directory.join("settings.json");
    let mut settings: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| err.to_string())?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err.to_string()),
    };
    let settings_map = settings.as_object_mut().ok_or("客户端设置格式无效")?;
    let bookmarks = settings_map.entry("bookmarks").or_insert_with(|| json!([]));
    let bookmarks = bookmarks.as_array_mut().ok_or("书签设置格式无效")?;
    bookmarks.push(serde_json::to_value(bookmark).map_err(|err| err.to_string())?);
    let bookmarks = bookmarks.clone();
    std::fs::create_dir_all(directory).map_err(|err| err.to_string())?;
    let temporary = directory.join(format!("settings-{:032x}.tmp", rand::random::<u128>()));
    let bytes = serde_json::to_vec(&settings).map_err(|err| err.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|err| err.to_string())?;
    if let Err(error) = fs::replace(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    let saved = serde_json::from_value(Value::Array(bookmarks)).map_err(|err| err.to_string())?;
    Ok(saved)
}

pub fn bookmark_options(
    bookmark: &Bookmark,
    protection: &dyn KeyProtection,
) -> Result<Options, String> {
    let passwords: [String; 2] = if bookmark.credentials.is_empty() {
        Default::default()
    } else {
        let encrypted = STANDARD
            .decode(&bookmark.credentials)
            .map_err(|_| "书签密码格式无效")?;
        let plaintext = Zeroizing::new(protection.open(&encrypted)?);
        serde_json::from_slice(&plaintext).map_err(|_| "书签密码格式无效")?
    };
    let [password, channel_password] = passwords;
    Ok(Options {
        address: bookmark.address.clone(),
        nickname: bookmark.nickname.clone(),
        default_channel: bookmark.default_channel.clone(),
        password,
        channel_password,
        allow_insecure: false,
        trust_fingerprint: None,
        reset_pin: None,
        trust_confirm: None,
        trust_confirm_timeout: crate::DEFAULT_TRUST_CONFIRM_TIMEOUT,
        confirm_new_servers: false,
        trust_notice: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_accepts_null_and_missing_fields_like_the_old_field_helper() {
        let bookmark: Bookmark = serde_json::from_str(r#"{"id":"x","credentials":null}"#).unwrap();
        assert_eq!(bookmark.id, "x");
        assert_eq!(bookmark.credentials, "");
        assert_eq!(bookmark.name, "");
    }

    #[test]
    fn load_bookmarks_skips_bad_entries_and_keeps_good_ones() {
        let directory =
            std::env::temp_dir().join(format!("ycall-settings-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("settings.json"),
            br#"{"bookmarks":[{"id":"good","name":"Good"}, 42, "nonsense"]}"#,
        )
        .unwrap();
        let (loaded, notice) = load_bookmarks(&directory);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Good");
        assert!(notice.contains("2"));
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn credentials_seal_open_roundtrip_and_outer_shape() {
        use crate::protection::platform;
        let protection = platform();
        let encrypted = credentials(protection, "pw-one", "pw-two").unwrap();
        let raw = STANDARD.decode(&encrypted).unwrap();
        assert!(!raw.windows(6).any(|window| window == b"pw-one"));
        let text = protection.open(&raw).unwrap();
        assert_eq!(
            serde_json::from_slice::<[String; 2]>(&text).unwrap(),
            ["pw-one", "pw-two"]
        );
        let bookmark = Bookmark {
            credentials: encrypted,
            ..Default::default()
        };
        let options = bookmark_options(&bookmark, protection).unwrap();
        assert_eq!(options.password, "pw-one");
        assert_eq!(options.channel_password, "pw-two");
    }

    #[test]
    fn bookmark_roundtrip_keeps_the_existing_json_fields() {
        let text = r#"{"id":"id1","name":"N","address":"http://127.0.0.1:3040","nickname":"nick","default_channel":"c","credentials":"","unknown":1}"#;
        let bookmark: Bookmark = serde_json::from_str(text).unwrap();
        assert_eq!(bookmark.name, "N");
        let value = serde_json::to_value(&bookmark).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "address",
                "credentials",
                "default_channel",
                "id",
                "name",
                "nickname"
            ]
        );
    }

    #[test]
    fn save_bookmark_keeps_top_level_keys_and_appends() {
        let directory =
            std::env::temp_dir().join(format!("ycall-settings-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("settings.json"),
            br#"{"other":1,"bookmarks":[{"id":"old","name":"Old","address":"http://x.invalid","nickname":"n","default_channel":"","credentials":""}]}"#,
        )
        .unwrap();
        let saved = save_bookmark(
            &directory,
            Bookmark {
                id: "new".into(),
                name: "New".into(),
                address: "http://127.0.0.1:3040".into(),
                nickname: "me".into(),
                default_channel: String::new(),
                credentials: String::new(),
            },
        )
        .unwrap();
        assert_eq!(saved.len(), 2);
        let document: Value =
            serde_json::from_slice(&std::fs::read(directory.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(document["other"], 1);
        assert_eq!(document["bookmarks"].as_array().unwrap().len(), 2);
        assert_eq!(document["bookmarks"][0]["name"], "Old");
        assert_eq!(document["bookmarks"][1]["name"], "New");
        let (loaded, notice) = load_bookmarks(&directory);
        assert!(notice.is_empty());
        assert_eq!(loaded.len(), 2);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}

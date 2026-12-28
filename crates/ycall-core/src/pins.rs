//! Server identity pins: address to server UUID. The file format and path are
//! frozen; existing server-pins.json must keep loading unchanged.
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::Path,
};

pub(crate) fn pin(directory: &Path, address: &str, server: &str, save: bool) -> Result<(), String> {
    let mut pins = load(directory)?;
    if pins.get(address).is_some_and(|known| known != server) {
        return Err("服务器身份已改变，请核对地址和服务器后再连接".into());
    }
    if save && !pins.contains_key(address) {
        if pins.len() >= 100 {
            return Err("服务器身份记录已满".into());
        }
        pins.insert(address.into(), server.into());
        write(directory, &pins)?;
    }
    Ok(())
}

/// Bind an origin to the UUID the user explicitly accepted after a UUID or
/// fingerprint change. Unlike [`pin`], this may replace an existing mapping;
/// call it only after explicit confirmation and a valid Welcome. The JSON
/// format is unchanged. Replacing an existing origin does not grow the map.
pub(crate) fn pin_after_confirmation(
    directory: &Path,
    address: &str,
    server: &str,
) -> Result<(), String> {
    let mut pins = load(directory)?;
    if pins.get(address).is_some_and(|known| known == server) {
        return Ok(());
    }
    if !pins.contains_key(address) && pins.len() >= 100 {
        return Err("服务器身份记录已满".into());
    }
    pins.insert(address.into(), server.into());
    write(directory, &pins)
}

pub(crate) fn load(directory: &Path) -> Result<BTreeMap<String, String>, String> {
    let path = directory.join("server-pins.json");
    let pins = match std::fs::File::open(&path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(65537)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > 65536 {
                return Err("服务器身份记录过大".into());
            }
            serde_json::from_slice(&bytes).map_err(|_| "服务器身份记录损坏，原文件已保留")?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.to_string()),
    };
    Ok(pins)
}

pub(crate) fn write(directory: &Path, pins: &BTreeMap<String, String>) -> Result<(), String> {
    let path = directory.join("server-pins.json");
    let temporary = directory.join("server-pins.pending");
    let mut file = std::fs::File::create(&temporary).map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(pins).map_err(|e| e.to_string())?)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    drop(file);
    crate::fs::replace(&temporary, &path)
}

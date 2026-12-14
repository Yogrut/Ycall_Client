use std::path::Path;

/// Replace `path` with an already-written temporary file in the same directory.
pub(crate) fn replace(temporary: &Path, path: &Path) -> Result<(), String> {
    std::fs::rename(temporary, path).map_err(|err| err.to_string())
}

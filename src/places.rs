//! Where things are kept on this computer.

use std::path::{Path, PathBuf};
use wasmtime::{Result, format_err};

/// Where the user's data goes: `$POCKETBOX_DATA_DIR`, else `pocketbox` where the system has it.
pub fn data_dir() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(dir) = var("POCKETBOX_DATA_DIR") {
        return Ok(std::path::absolute(dir)?);
    }
    let dir = if cfg!(windows) {
        var("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| Path::new(&home).join("Library/Application Support"))
    } else {
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| var("HOME").map(|home| Path::new(&home).join(".local/share")))
    };
    dir.map(|dir| dir.join("pocketbox"))
        .ok_or_else(|| format_err!("no home directory; set POCKETBOX_DATA_DIR"))
}

/// Where downloads go: `$POCKETBOX_CACHE_DIR`, else `pocketbox` in the user's cache directory.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("POCKETBOX_CACHE_DIR").filter(|d| !d.is_empty()) {
        return dir.into();
    }
    unkernel_rs::default_cache_dir()
        .iter()
        .map(|part| match part.to_str() {
            Some("unkernel-rs") => "pocketbox".as_ref(),
            _ => part,
        })
        .collect()
}

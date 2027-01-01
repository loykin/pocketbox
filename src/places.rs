//! Where things are kept on this computer.

use crate::{Error, Result};
use std::path::PathBuf;

/// Where the user's data goes: `$POCKETBOX_DATA_DIR`, else `pocketbox` where the system has it.
pub fn data_dir() -> Result<PathBuf> {
    let dir = std::env::var_os("POCKETBOX_DATA_DIR").filter(|v| !v.is_empty());
    if let Some(dir) = dir {
        return Ok(std::path::absolute(dir)?);
    }
    pocketbox_host::places::data()
        .map(|dir| dir.join("pocketbox"))
        .ok_or_else(|| Error::other("no home directory; set POCKETBOX_DATA_DIR"))
}

/// Where downloads go: `$POCKETBOX_CACHE_DIR`, else `pocketbox` in the user's cache directory.
pub fn cache_dir() -> PathBuf {
    let var = |name| std::env::var_os(name).filter(|v: &std::ffi::OsString| !v.is_empty());
    if let Some(dir) = var("POCKETBOX_CACHE_DIR") {
        return dir.into();
    }
    // The VM library asks for HOME before LOCALAPPDATA, and Git Bash and its like set HOME on
    // Windows. The same user would keep one cache when they start from there and another from a
    // plain prompt, and compile the kernel once for each. What was set on purpose still wins.
    if var("UNKERNEL_RS_CACHE_DIR").is_none()
        && var("XDG_CACHE_HOME").is_none()
        && let Some(local) = pocketbox_host::places::local()
    {
        return local.join("pocketbox").join("cache");
    }
    unkernel_rs::default_cache_dir()
        .iter()
        .map(|part| match part.to_str() {
            Some("unkernel-rs") => "pocketbox".as_ref(),
            _ => part,
        })
        .collect()
}

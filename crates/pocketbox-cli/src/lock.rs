//! One system at a time for a disk that is written: two would destroy it.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use wasmtime::{Result, bail, format_err};

static HELD: Mutex<Option<HashMap<PathBuf, File>>> = Mutex::new(None);

/// Makes `disk`, which may not be there yet, this process's until it ends, however it ends.
/// `what` is for the message if another one has it.
pub fn disk(disk: &Path, what: &str) -> Result<()> {
    // The same disk by another name is the same disk.
    let disk = disk.canonicalize().or_else(|_| std::path::absolute(disk))?;
    // Not the disk itself: on Windows a lock keeps out other handles of the same process too.
    let mut path = disk.into_os_string();
    path.push(".lock");
    let path = PathBuf::from(path);
    let mut held = HELD.lock().unwrap();
    let held = held.get_or_insert_default();
    if held.contains_key(&path) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format_err!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => held.insert(path, file),
        Err(TryLockError::WouldBlock) => bail!("{what} in use by another run; try again after it"),
        Err(TryLockError::Error(e)) => bail!("{}: {e}", path.display()),
    };
    Ok(())
}

//! One system at a time for a disk that is written: two would destroy it.

use pocketbox_host::{Driver, Lock, System};
use std::collections::HashMap;
use std::fs::File;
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
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format_err!("{}: {e}", path.display()))?;
    // The file is there now, so this is the one name it has. On Windows `canonicalize` of a path
    // that exists begins with `\\?\` and `absolute` of one that does not never does, so a disk
    // locked before it was made and again after would be two disks here, and the second lock
    // would meet the first and say another run holds it.
    let key = path.canonicalize().unwrap_or_else(|_| path.clone());
    let mut held = HELD.lock().unwrap();
    let held = held.get_or_insert_default();
    if held.contains_key(&key) {
        return Ok(());
    }
    match System.lock(&file, Lock::Alone) {
        Ok(true) => held.insert(key, file),
        Ok(false) => bail!("{what} in use by another run; try again after it"),
        Err(e) => bail!("{}: {e}", path.display()),
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_disk_locked_before_it_is_made_is_the_same_disk_after() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tools.qcow2");
        // `new` locks the box before it writes it, and what opens it afterwards locks it again.
        super::disk(&path, "it is").unwrap();
        std::fs::File::create(&path).unwrap();
        super::disk(&path, "it is").expect("the same disk, now that it is there");
    }
}

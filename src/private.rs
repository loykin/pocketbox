//! `--private`: folders of the guest that this user keeps on this computer, apart from the state
//! file, which can then be given to others without the logins of whoever made it.
//!
//! They are on a disk of their own, not in a shared folder: programs keep databases beside their
//! logins, and those need shared memory and locks that a shared folder does not have.

use sha2::{Digest, Sha256};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use unkernel_rs::{ExecOptions, PRIVATE_LABEL, Vm};
use wasmtime::{Result, bail, format_err};

const HOME: &str = "/home/user";

/// Fails unless it can be the path of such a folder.
pub fn check(guest: &str) -> Result<()> {
    let mut parts = guest.split('/');
    let whole = parts.next() == Some("") && parts.clone().next().is_some();
    if !whole || parts.any(|p| matches!(p, "" | "." | "..")) || guest.contains([':', '\0']) {
        bail!("private folder {guest:?}: expected a plain path from / in the guest");
    }
    if guest == HOME {
        bail!("private folder {guest:?}: the state is there too, name one inside");
    }
    Ok(())
}

static LOCKS: Mutex<Vec<File>> = Mutex::new(Vec::new());

/// Where the user's data goes: `$POCKETBOX_DATA_DIR`, else `pocketbox` where the system has it.
fn data_dir() -> Result<PathBuf> {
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

/// The disk of the executable at `exe`. It goes by the path, not by a name an executable could
/// choose: one that came from somebody else does not get what another one keeps.
fn disk_of(exe: &Path) -> String {
    let hash = Sha256::digest(exe.as_os_str().as_encoded_bytes());
    let hash: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    let name = exe.file_stem().unwrap_or_default().to_string_lossy();
    format!("{}-{hash}.disk", file_name(&name))
}

/// `text` as a file name on every system.
fn file_name(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => out.push(b as char),
            // Not all systems tell a from A.
            _ => out.push_str(&format!("%{b:02x}")),
        }
    }
    out
}

/// Where the disk for these folders is or is to be made. It is this process's until it ends: two
/// systems that write to one disk destroy it.
pub fn disk(guests: &[String]) -> Result<PathBuf> {
    guests.iter().try_for_each(|guest| check(guest))?;
    let dir = data_dir()?.join("private");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .map_err(|e| format_err!("{}: {e}", dir.display()))?;
    let disk = dir.join(disk_of(&std::env::current_exe()?.canonicalize()?));
    // Not the disk itself: on Windows a lock keeps out other handles of the same process too.
    let lock = File::create(disk.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => LOCKS.lock().unwrap().push(lock),
        Err(TryLockError::WouldBlock) => {
            bail!("the private folders are in use: this executable is running already")
        }
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    Ok(disk)
}

/// Puts the folders of the disk in their places. The first time they get what is there already.
/// Directories in the home directory made on the way, such as `.config`, are the user's.
const MOUNT: &str = r#"
set -ef
all=/run/private
for disk in $(cd /dev && ls | grep '^wd'); do
    disk=/dev/$disk
    [ "$(dd if=$disk bs=8 skip=143 count=2 2>/dev/null | tr -d '\0')" = LABEL ] && break
done
mkdir -m 700 $all
mount -t ext4 -o noatime,discard,commit=1 $disk $all
for to; do
    kept=$all/folders$to/kept
    case $to in /home/user/*) who=user:user ;; *) who=root:root ;; esac
    if [ ! -d "$kept" ]; then
        rm -rf "$kept.new"
        mkdir -p "$kept.new"
        chmod 700 "$kept.new"
        chown $who "$kept.new"
        [ ! -d "$to" ] || cp -a "$to/." "$kept.new"
        mv "$kept.new" "$kept"
    fi
    up=
    IFS=/
    for part in ${to#/}; do
        up=$up/$part
        [ -d "$up" ] && continue
        mkdir "$up"
        case $up in /home/user/*) chown -h user:user "$up" ;; esac
    done
    unset IFS
    mount --bind "$kept" "$to"
done
"#;

pub fn mount(vm: &Vm, guests: &[String]) -> Result<()> {
    let script = MOUNT.replace("LABEL", PRIVATE_LABEL);
    let mut args = vec!["-c".to_string(), script, "sh".to_string()];
    args.extend(guests.iter().cloned());
    // One inside another comes after it.
    args[3..].sort();
    let mut mount = ExecOptions::new("sh", args);
    mount.user = Some("root".into());
    let done = vm.exec(&mount)?;
    if done.exit_code != Some(0) {
        bail!("private folders: {}", done.stderr_lossy().trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_private_folders() {
        for good in ["/home/user/.agent", "/root/.a", "/a"] {
            check(good).unwrap();
        }
        for bad in ["", "/", "a", "/a/", "//a", "/a/../b", "/a/.", "/a:b", HOME] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn each_executable_has_its_own() {
        let one = disk_of(Path::new("/x/My box"));
        assert!(one.starts_with("%4dy%20box-"), "{one}");
        assert_eq!(one, disk_of(Path::new("/x/My box")));
        assert_ne!(one, disk_of(Path::new("/y/My box")));
        assert_ne!(file_name("a"), file_name("A"));
    }
}

//! Files, where systems differ.

use crate::system;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

/// Whether this system can sign executables for macOS, without which those do not run.
pub const SIGNS_FOR_MACOS: bool = cfg!(target_os = "macos");

/// Reads what the file has there, and zeros after its end. Nobody may count on the position of
/// `file` after this or the others here.
pub fn read_or_zeros(file: &File, mut dst: &mut [u8], mut at: u64) -> io::Result<()> {
    while !dst.is_empty() {
        match system::read_at(file, dst, at) {
            Ok(0) => {
                dst.fill(0);
                break;
            }
            Ok(n) => {
                dst = &mut dst[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads all of `dst`, or fails with [`io::ErrorKind::UnexpectedEof`].
pub fn read_exact_at(file: &File, mut dst: &mut [u8], mut at: u64) -> io::Result<()> {
    while !dst.is_empty() {
        match system::read_at(file, dst, at) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                dst = &mut dst[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all of `src` there. The file gets longer if it has to.
pub fn write_all_at(file: &File, src: &[u8], at: u64) -> io::Result<()> {
    system::write_all_at(file, src, at)
}

/// Puts a finished file in the place of another, which then is the old or the new one and never
/// a part. Where something else that has either open can prevent that, a scanner reading what was
/// just written or an executable that ended a moment ago, it is tried again for `patience`.
/// [`is_held`] says whether that was not enough.
pub fn replace(mut file: NamedTempFile, path: &Path, patience: Duration) -> io::Result<()> {
    let since = Instant::now();
    loop {
        let Err(e) = file.persist(path) else {
            return Ok(());
        };
        if !is_held(&e.error) || since.elapsed() >= patience {
            return Err(e.error);
        }
        file = e.file;
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether it may have failed only because something else has the file open.
pub fn is_held(error: &io::Error) -> bool {
    system::is_held(error)
}

/// Makes a copy of `len` bytes of `file` at `to`, in the folder `folder`, if the system can do it
/// without copying the data, and says whether it did. `to` is there only when it is complete.
pub fn copy_quickly(file: &File, len: u64, folder: &Path, to: &Path) -> io::Result<bool> {
    system::copy_quickly(file, len, folder, to)
}

/// What is created with them is only for this user, where the folder does not see to that.
pub fn only_mine(options: &mut OpenOptions) -> &mut OpenOptions {
    system::only_mine(options)
}

/// Makes the folder, and those it is in. New ones are only for this user.
pub fn create_private_folder(path: &Path) -> io::Result<()> {
    system::create_private_folder(path)
}

/// Lets the same users do the same with `to` as with `from`, where the folder does not say that.
pub fn copy_permissions(from: &File, to: &File) -> io::Result<()> {
    system::copy_permissions(from, to)
}

/// Lets its owner write to what was copied from a file that nobody is to change.
pub fn let_owner_write(path: &Path) -> io::Result<()> {
    system::let_owner_write(path)
}

/// Makes `file` executable, where that is a property of a file.
pub fn make_executable(file: &File) -> io::Result<()> {
    system::make_executable(file)
}

/// Who may do what with it, as Linux has it: the last nine bits. All may do all but write where
/// the system does not say what is a program.
pub fn mode_of(meta: &Metadata) -> u16 {
    system::mode_of(meta)
}

/// A path of this system as Linux writes it.
pub fn with_slashes(path: &str) -> String {
    system::with_slashes(path)
}

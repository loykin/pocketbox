//! Linux, macOS and the like.

use crate::places::var;
use crate::terminal::Signal;
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const HOME: &str = "HOME";

pub fn data() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return var("HOME").map(|home| Path::new(&home).join("Library/Application Support"));
    }
    var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| var("HOME").map(|home| Path::new(&home).join(".local/share")))
}

pub fn local() -> Option<PathBuf> {
    None
}

pub fn read_at(file: &File, dst: &mut [u8], at: u64) -> io::Result<usize> {
    FileExt::read_at(file, dst, at)
}

pub fn write_all_at(file: &File, src: &[u8], at: u64) -> io::Result<()> {
    FileExt::write_all_at(file, src, at)
}

/// A file can be replaced whoever has it open.
pub fn is_held(_: &io::Error) -> bool {
    false
}

pub fn copy_quickly(mut file: &File, len: u64, folder: &Path, to: &Path) -> io::Result<bool> {
    // On macOS the copy has the position of `file`.
    file.seek(SeekFrom::Start(0))?;
    let from = format!("/dev/fd/{}", file.as_raw_fd());
    let quick = tempfile::tempdir_in(folder)?;
    let path = quick.path().join("copy");
    if !std::fs::copy(from, &path).is_ok_and(|count| count == len) {
        return Ok(false);
    }
    // Nobody may be allowed to write to it.
    File::open(&path)?.sync_all()?;
    let path = tempfile::TempPath::try_from_path(path)?;
    path.persist_noclobber(to)
        .map_err(|e| io::Error::new(e.error.kind(), e))?;
    Ok(true)
}

pub fn only_mine(options: &mut OpenOptions) -> &mut OpenOptions {
    options.mode(0o600)
}

pub fn create_private_folder(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

pub fn copy_permissions(from: &File, to: &File) -> io::Result<()> {
    to.set_permissions(from.metadata()?.permissions())
}

pub fn let_owner_write(path: &Path) -> io::Result<()> {
    let mode = std::fs::metadata(path)?.permissions().mode();
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode | 0o200))
}

pub fn make_executable(file: &File) -> io::Result<()> {
    file.set_permissions(PermissionsExt::from_mode(0o755))
}

pub fn mode_of(meta: &Metadata) -> u16 {
    (meta.permissions().mode() & 0o777) as u16
}

pub fn with_slashes(path: &str) -> String {
    path.into()
}

pub fn terminal_size() -> Option<(u16, u16)> {
    // SAFETY: it writes one of these, or fails if the output is not a terminal.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        let known = libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0;
        (known && ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col, ws.ws_row))
    }
}

pub struct RawMode {
    fd: i32,
    orig: libc::termios,
}

impl RawMode {
    pub fn enter() -> Option<Self> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: it fills in one of these, or fails if the input is not a terminal.
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::isatty(fd) != 1 || libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            (libc::tcsetattr(fd, libc::TCSANOW, &raw) == 0).then_some(Self { fd, orig })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: what it was before.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

pub fn listen(
    tell: Box<dyn Fn(Signal) -> bool + Send + Sync>,
    grace: Duration,
    _size: fn() -> (u16, u16),
) {
    // SAFETY: only valid signals, and a set and an action that are initialised.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGWINCH] {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut action);
            // Whoever started us, `nohup` for one, may not want us to hear of it.
            if action.sa_sigaction != libc::SIG_IGN {
                libc::sigaddset(&mut set, signal);
            }
        }
        // All threads that are started from now on have it so too.
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let mut stops = 0;
        loop {
            let mut signal = 0;
            // SAFETY: as above.
            if unsafe { libc::sigwait(&set, &mut signal) } != 0 {
                return;
            }
            let name = match signal {
                libc::SIGTERM => "TERM",
                libc::SIGINT => "INT",
                libc::SIGHUP => "HUP",
                _ => {
                    tell(Signal::Resize);
                    continue;
                }
            };
            stops += 1;
            if stops == 3 {
                std::process::exit(128 + signal);
            }
            tell(Signal::Stop(name, grace));
        }
    });
}

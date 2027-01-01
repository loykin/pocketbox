//! Windows. What a file is allowed comes from the folder it is in, so there is nothing to do for
//! that here.

use crate::places::var;
use crate::terminal::Signal;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_HANDLE_EOF: i32 = 38;

const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetConsoleMode(handle: RawHandle, mode: *mut u32) -> i32;
    fn SetConsoleMode(handle: RawHandle, mode: u32) -> i32;
    fn GetConsoleScreenBufferInfo(handle: RawHandle, info: *mut ScreenBufferInfo) -> i32;
    fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
}

/// CONSOLE_SCREEN_BUFFER_INFO
#[repr(C)]
#[derive(Default)]
struct ScreenBufferInfo {
    size: [i16; 2],
    cursor: [i16; 2],
    attributes: u16,
    /// Left, top, right and bottom of what is seen, all inside it.
    window: [i16; 4],
    largest: [i16; 2],
}

pub const HOME: &str = "USERPROFILE";

pub fn data() -> Option<PathBuf> {
    local()
}

pub fn local() -> Option<PathBuf> {
    var("LOCALAPPDATA").map(PathBuf::from)
}

pub fn read_at(file: &File, dst: &mut [u8], at: u64) -> io::Result<usize> {
    match file.seek_read(dst, at) {
        // It says so where a read starts after the end.
        Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF) => Ok(0),
        read => read,
    }
}

pub fn write_all_at(file: &File, mut src: &[u8], mut at: u64) -> io::Result<()> {
    while !src.is_empty() {
        let n = file.seek_write(src, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        src = &src[n..];
        at += n as u64;
    }
    Ok(())
}

pub fn is_held(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

pub fn copy_quickly(_: &File, _: u64, _: &Path, _: &Path) -> io::Result<bool> {
    Ok(false)
}

pub fn only_mine(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

pub fn create_private_folder(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

pub fn copy_permissions(_: &File, _: &File) -> io::Result<()> {
    Ok(())
}

pub fn let_owner_write(_: &Path) -> io::Result<()> {
    Ok(())
}

pub fn make_executable(_: &File) -> io::Result<()> {
    Ok(())
}

pub fn mode_of(_: &Metadata) -> u16 {
    0o755
}

pub fn with_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

pub fn terminal_size() -> Option<(u16, u16)> {
    let mut info = ScreenBufferInfo::default();
    // SAFETY: it writes one of these, or fails if the output is not a console.
    let known = unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) } != 0;
    let [left, top, right, bottom] = info.window.map(i32::from);
    match (
        u16::try_from(right - left + 1),
        u16::try_from(bottom - top + 1),
    ) {
        (Ok(columns @ 1..), Ok(rows @ 1..)) if known => Some((columns, rows)),
        _ => None,
    }
}

pub struct RawMode {
    input: RawHandle,
    output: RawHandle,
    input_mode: u32,
    output_mode: u32,
}

impl RawMode {
    pub fn enter() -> Option<Self> {
        let input = io::stdin().as_raw_handle();
        let output = io::stdout().as_raw_handle();
        let mut input_mode = 0;
        let mut output_mode = 0;
        // Terminal queries need console handles in both directions.
        if unsafe {
            GetConsoleMode(input, &mut input_mode) == 0
                || GetConsoleMode(output, &mut output_mode) == 0
        } {
            return None;
        }

        // The guest PTY handles line editing, echo, and Ctrl+C.
        let raw_input = (input_mode
            & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        if unsafe { SetConsoleMode(input, raw_input) } == 0 {
            return None;
        }

        let guard = Self {
            input,
            output,
            input_mode,
            output_mode,
        };
        let vt_output = output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        if unsafe { SetConsoleMode(output, vt_output) } == 0 {
            return None;
        }
        Some(guard)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            SetConsoleMode(self.output, self.output_mode);
            SetConsoleMode(self.input, self.input_mode);
        }
    }
}

/// Who is told, and how long it gets.
struct Listener {
    tell: Box<dyn Fn(Signal) -> bool + Send + Sync>,
    grace: Duration,
}

static LISTENER: OnceLock<Listener> = OnceLock::new();
static STOPS: AtomicU32 = AtomicU32::new(0);

extern "system" fn handle(kind: u32) -> i32 {
    // Ctrl+C and Ctrl+Break; the others are the end of the console or of the session.
    let key = kind < 2;
    if key && STOPS.fetch_add(1, Ordering::Relaxed) == 2 {
        return 0;
    }
    let Some(Listener { tell, grace }) = LISTENER.get() else {
        return 0;
    };
    let name = if key { "INT" } else { "TERM" };
    tell(Signal::Stop(name, if key { *grace } else { *grace / 4 }));
    if !key {
        // The process ends as soon as this returns.
        std::thread::sleep(*grace);
    }
    1
}

pub fn listen(
    tell: Box<dyn Fn(Signal) -> bool + Send + Sync>,
    grace: Duration,
    size: fn() -> (u16, u16),
) {
    if LISTENER.set(Listener { tell, grace }).is_err() {
        return;
    }
    // SAFETY: the handler is there as long as the process.
    unsafe { SetConsoleCtrlHandler(handle, 1) };
    // Windows says so only among the keys, which are read as text.
    std::thread::spawn(move || {
        let mut last = size();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let now = size();
            if now != last && !LISTENER.get().is_some_and(|l| (l.tell)(Signal::Resize)) {
                return;
            }
            last = now;
        }
    });
}

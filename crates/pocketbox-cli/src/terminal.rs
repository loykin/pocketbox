//! The terminal of the command, and the signals it gets.

use pocketbox::boxes::running::{Event, GRACE};
use std::io::{self, IsTerminal};
use std::sync::mpsc::{Receiver, Sender, channel};

/// Tells somebody who waits how far it is, until it is dropped.
pub struct Progress(bool);

impl Progress {
    pub fn new() -> Self {
        Self(io::stderr().is_terminal())
    }

    pub fn show(&self, done: u64, all: u64) {
        if self.0 {
            eprint!("\r{:3} %", done * 100 / all);
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.0 {
            eprint!("\r      \r");
        }
    }
}

/// While there is one, the terminal passes keys on as they are.
#[cfg(unix)]
pub struct RawModeGuard {
    fd: i32,
    orig: libc::termios,
    active: bool,
}

#[cfg(unix)]
impl RawModeGuard {
    pub fn enter() -> Self {
        let fd = libc::STDIN_FILENO;
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::isatty(fd) == 1 && libc::tcgetattr(fd, &mut orig) == 0 {
                let mut raw = orig;
                libc::cfmakeraw(&mut raw);
                let active = libc::tcsetattr(fd, libc::TCSANOW, &raw) == 0;
                return Self { fd, orig, active };
            }
            Self {
                fd,
                orig,
                active: false,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
        }
    }
}

#[cfg(windows)]
pub use windows_console::{RawModeGuard, terminal_size};

#[cfg(windows)]
mod windows_console {
    use std::io;
    use std::os::windows::io::{AsRawHandle, RawHandle};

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

    pub fn terminal_size() -> (u16, u16) {
        let mut info = ScreenBufferInfo::default();
        // SAFETY: it writes one of these, or fails if the output is not a console.
        let known =
            unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) } != 0;
        let [left, top, right, bottom] = info.window.map(i32::from);
        match (
            u16::try_from(right - left + 1),
            u16::try_from(bottom - top + 1),
        ) {
            (Ok(columns @ 1..), Ok(rows @ 1..)) if known => (columns, rows),
            _ => (80, 24),
        }
    }

    pub struct RawModeGuard {
        input: RawHandle,
        output: RawHandle,
        input_mode: u32,
        output_mode: u32,
    }

    impl RawModeGuard {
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
            let vt_output =
                output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if unsafe { SetConsoleMode(output, vt_output) } == 0 {
                return None;
            }
            Some(guard)
        }
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.output, self.output_mode);
                SetConsoleMode(self.input, self.input_mode);
            }
        }
    }
}

#[cfg(unix)]
pub fn terminal_size() -> (u16, u16) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return (ws.ws_col, ws.ws_row);
        }
    }
    (80, 24)
}

#[cfg(not(any(unix, windows)))]
pub fn terminal_size() -> (u16, u16) {
    (80, 24)
}

/// From here on, what would end this process comes as events. If they do not help, the third
/// time it ends as it would have. `size` is that of the terminal.
pub fn events(size: fn() -> (u16, u16)) -> (Sender<Event>, Receiver<Event>) {
    let (sender, receiver) = channel();
    system::listen(sender.clone(), size);
    (sender, receiver)
}

#[cfg(unix)]
mod system {
    use super::{Event, GRACE, Sender};

    pub fn listen(sender: Sender<Event>, _size: fn() -> (u16, u16)) {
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
                        let _ = sender.send(Event::Resize);
                        continue;
                    }
                };
                stops += 1;
                if stops == 3 {
                    std::process::exit(128 + signal);
                }
                let _ = sender.send(Event::Stop(name, GRACE));
            }
        });
    }
}

#[cfg(windows)]
mod system {
    use super::{Event, GRACE, Sender};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    static SENDER: OnceLock<Sender<Event>> = OnceLock::new();
    static STOPS: AtomicU32 = AtomicU32::new(0);

    extern "system" fn handle(kind: u32) -> i32 {
        // Ctrl+C and Ctrl+Break; the others are the end of the console or of the session.
        let key = kind < 2;
        if key && STOPS.fetch_add(1, Ordering::Relaxed) == 2 {
            return 0;
        }
        if let Some(sender) = SENDER.get() {
            let name = if key { "INT" } else { "TERM" };
            let _ = sender.send(Event::Stop(name, if key { GRACE } else { GRACE / 4 }));
        }
        if !key {
            // The process ends as soon as this returns.
            std::thread::sleep(GRACE);
        }
        1
    }

    pub fn listen(sender: Sender<Event>, size: fn() -> (u16, u16)) {
        if SENDER.set(sender.clone()).is_ok() {
            // SAFETY: the handler is there as long as the process.
            unsafe { SetConsoleCtrlHandler(handle, 1) };
        }
        // Windows says so only among the keys, which are read as text.
        std::thread::spawn(move || {
            let mut last = size();
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let now = size();
                if now != last && sender.send(Event::Resize).is_err() {
                    return;
                }
                last = now;
            }
        });
    }
}

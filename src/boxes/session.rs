//! A command in a box, for whoever started it: what goes in and out, signals, and how it ended. It
//! speaks with the terminal server of the guest, over a stream that may lead through another
//! process.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unkernel_rs::VsockStream;
use wasmtime::{Result, bail, format_err};

/// The port of the terminal server, and what it is sent and sends.
pub const PORT: u32 = 1022;
const OPEN: u8 = 1;
const DATA: u8 = 2;
const RESIZE: u8 = 3;
const EXIT: u8 = 4;
const ERROR: u8 = 5;
pub const SIGNAL: u8 = 6;
const STDIN_END: u8 = 7;
const STDERR: u8 = 8;
const PIECE: usize = 4096;

/// What a command has to end after it was asked to. Those who stop us often wait ten seconds,
/// and the disk needs some of them.
pub const GRACE: Duration = Duration::from_secs(8);

/// What a session goes over.
pub trait Stream: Send + Sync + 'static {
    /// Returns when there is something to read, or lets the read wait for it.
    fn wait(&self) -> io::Result<()>;
    fn read_some(&self, dst: &mut [u8]) -> io::Result<usize>;
    /// Writes some of it: nothing, if there is no room for a while.
    fn write_some(&self, src: &[u8]) -> io::Result<usize>;
    fn end(&self);
}

impl Stream for VsockStream {
    fn wait(&self) -> io::Result<()> {
        self.wait_readable(None)
    }
    fn read_some(&self, dst: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(dst, None)
    }
    fn write_some(&self, src: &[u8]) -> io::Result<usize> {
        self.write_some(src)
    }
    fn end(&self) {
        self.close();
    }
}

impl Stream for TcpStream {
    fn wait(&self) -> io::Result<()> {
        Ok(())
    }
    fn read_some(&self, dst: &mut [u8]) -> io::Result<usize> {
        (&*self).read(dst)
    }
    fn write_some(&self, src: &[u8]) -> io::Result<usize> {
        (&*self).write(src)
    }
    fn end(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

/// What was on its way when a line was held.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Rest {
    out: Vec<u8>,
    input: Vec<u8>,
    stdin_over: bool,
}

const FREE: u8 = 0;
const HELD: u8 = 1;
const OVER: u8 = 2;

/// A connection with the terminal server, that can be held and go on in another process.
pub struct Line<S> {
    pub stream: S,
    /// What the other side had no room for yet.
    out: Mutex<Vec<u8>>,
    /// What was not taken yet.
    input: Mutex<Vec<u8>>,
    stdin_over: AtomicBool,
    held: AtomicU8,
    /// Whether what `receive` gave is still being used, for all that is known.
    in_use: AtomicBool,
    /// Whether the command runs.
    running: AtomicBool,
}

impl<S: Stream> Line<S> {
    pub fn new(stream: S, rest: Rest) -> Self {
        Self {
            stream,
            out: Mutex::new(rest.out),
            input: Mutex::new(rest.input),
            stdin_over: AtomicBool::new(rest.stdin_over),
            held: AtomicU8::new(FREE),
            in_use: AtomicBool::new(false),
            running: AtomicBool::new(false),
        }
    }

    /// Whether to go on, after a while if it is held.
    fn wait_free(&self) -> io::Result<bool> {
        match self.held.load(Ordering::SeqCst) {
            FREE => Ok(true),
            HELD => {
                std::thread::sleep(Duration::from_millis(1));
                Ok(false)
            }
            _ => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }

    fn send(&self, kind: u8, flags: u8, data: &[u8]) -> io::Result<()> {
        let frame = frame(kind, flags, data).map_err(|_| io::ErrorKind::InvalidInput)?;
        self.push(frame, kind == STDIN_END)
    }

    /// Sends what is there from before, and this.
    fn push(&self, frame: Vec<u8>, stdin_over: bool) -> io::Result<()> {
        let mut new = Some(frame);
        loop {
            let mut out = self.out.lock().unwrap();
            if self.held.load(Ordering::SeqCst) != FREE {
                drop(out);
                self.wait_free()?;
                continue;
            }
            // Behind what others could not send: frames stay whole.
            out.extend(new.take().unwrap_or_default());
            if stdin_over {
                self.stdin_over.store(true, Ordering::SeqCst);
            }
            if out.is_empty() {
                return Ok(());
            }
            let count = self.stream.write_some(&out)?;
            out.drain(..count);
        }
    }

    fn receive(&self) -> io::Result<(u8, Vec<u8>)> {
        self.in_use.store(false, Ordering::SeqCst);
        let mut wait = false;
        loop {
            if wait {
                self.stream.wait()?;
            }
            let mut input = self.input.lock().unwrap();
            if self.held.load(Ordering::SeqCst) != FREE {
                drop(input);
                self.wait_free()?;
                continue;
            }
            if input.len() >= 4 {
                let end = 4 + usize::from(u16::from_le_bytes([input[2], input[3]]));
                if input.len() >= end {
                    let data = input[4..end].to_vec();
                    let kind = input[0];
                    input.drain(..end);
                    self.in_use.store(true, Ordering::SeqCst);
                    return Ok((kind, data));
                }
            }
            if !std::mem::replace(&mut wait, true) {
                continue;
            }
            let mut piece = [0; 1 << 14];
            let count = self.stream.read_some(&mut piece)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            input.extend(&piece[..count]);
            wait = false;
        }
    }

    /// Whether it has a command, which has not ended.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Nothing is read or written until `release`. Gives what is on its way.
    pub fn hold(&self) -> Result<Rest> {
        self.held.store(HELD, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(2);
        let input = loop {
            // Both under the lock: what was taken is out, or not taken.
            let input = self.input.lock().unwrap();
            if !self.in_use.load(Ordering::SeqCst) {
                break input.clone();
            }
            drop(input);
            if Instant::now() > end {
                bail!("its output is not being taken, and would be lost");
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        Ok(Rest {
            out: self.out.lock().unwrap().clone(),
            input,
            stdin_over: self.stdin_over.load(Ordering::SeqCst),
        })
    }

    pub fn release(&self) {
        self.held.store(FREE, Ordering::SeqCst);
    }

    /// It goes on elsewhere, and is over here.
    pub fn leave(&self) {
        self.held.store(OVER, Ordering::SeqCst);
    }

    pub fn has_left(&self) -> bool {
        self.held.load(Ordering::SeqCst) == OVER
    }
}

pub struct Command {
    /// None is the user's shell.
    pub program: Vec<String>,
    pub user: Option<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    /// Whether it has our terminal, or else pipes.
    pub terminal: bool,
    /// Whether it gets our standard input, if it has no terminal.
    pub stdin: bool,
}

impl Command {
    fn encode(&self, (columns, rows): (u16, u16)) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for number in [1, rows, columns, 0, 0] {
            out.extend(number.to_le_bytes());
        }
        let mut option = |tag: u8, value: &str| -> Result<()> {
            let count = u16::try_from(value.len());
            let count = count.map_err(|_| format_err!("the command is too long"))?;
            if value.contains('\0') {
                bail!("the command has a zero byte in it");
            }
            out.push(tag);
            out.extend(count.to_le_bytes());
            out.extend(value.as_bytes());
            Ok(())
        };
        if self.terminal {
            let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into());
            option(1, &term)?;
        } else {
            option(133, "")?;
        }
        for (name, value) in &self.env {
            option(2, &format!("{name}={value}"))?;
        }
        for part in &self.program {
            option(131, part)?;
        }
        if let Some(cwd) = &self.cwd {
            option(132, cwd)?;
        }
        match self.user.as_deref().unwrap_or("user") {
            "root" | "0" => option(7, "")?,
            user if user.contains([':', '\n']) => bail!("{user:?} is not the name of a user"),
            user => option(7 | 128, user)?,
        }
        Ok(out)
    }
}

pub fn frame(kind: u8, flags: u8, data: &[u8]) -> Result<Vec<u8>> {
    let count = u16::try_from(data.len()).map_err(|_| format_err!("the command is too long"))?;
    let mut out = vec![kind, flags];
    out.extend(count.to_le_bytes());
    out.extend(data);
    Ok(out)
}

/// What it is, its flags and what is in it.
pub fn read_frame(stream: &mut impl Read) -> io::Result<(u8, u8, Vec<u8>)> {
    let mut head = [0; 4];
    stream.read_exact(&mut head)?;
    let mut data = vec![0; u16::from_le_bytes([head[2], head[3]]).into()];
    stream.read_exact(&mut data)?;
    Ok((head[0], head[1], data))
}

pub enum Event {
    /// The command is to end, after this time by force.
    Stop(&'static str, Duration),
    Resize,
}

/// Starts the command.
pub fn start<S: Stream>(line: &Line<S>, command: &Command, size: fn() -> (u16, u16)) -> Result<()> {
    let open = command.encode(size())?;
    line.send(OPEN, 0, &open).map_err(gone)?;
    loop {
        match line.receive().map_err(gone)? {
            (OPEN, _) => break,
            (ERROR, text) => bail!("{}", String::from_utf8_lossy(&text).escape_debug()),
            _ => {}
        }
    }
    if !command.terminal && !command.stdin {
        // This fails if the command is over already. What it left is still to be received.
        let _ = line.send(STDIN_END, 0, &[]);
    }
    Ok(())
}

fn gone(e: io::Error) -> wasmtime::Error {
    format_err!("the box was stopped or paused: {e}")
}

/// Goes on with a command that was started before, for a new terminal.
pub fn go_on<S: Stream>(line: &Line<S>, command: &Command, size: fn() -> (u16, u16)) {
    // As in `start`, it may be over.
    let _ = line.push(Vec::new(), false);
    if command.terminal {
        // Programs draw anew when it changes.
        let (columns, rows) = size();
        for rows in [rows.saturating_sub(1).max(1), rows] {
            let numbers = [rows, columns, 0, 0].map(u16::to_le_bytes);
            let _ = line.send(RESIZE, 0, numbers.as_flattened());
        }
    } else if !command.stdin && !line.stdin_over.load(Ordering::SeqCst) {
        let _ = line.send(STDIN_END, 0, &[]);
    }
}

/// Connects us with the command until it ends, and says with what, as shells do.
pub fn run<S: Stream>(
    line: Arc<Line<S>>,
    command: &Command,
    events: Receiver<Event>,
    size: fn() -> (u16, u16),
) -> Result<i32> {
    line.running.store(true, Ordering::SeqCst);
    let (to, terminal) = (line.clone(), command.terminal);
    std::thread::spawn(move || {
        let mut asked = false;
        for event in events {
            match event {
                Event::Resize if terminal => {
                    let (columns, rows) = size();
                    let numbers = [rows, columns, 0, 0].map(u16::to_le_bytes);
                    let _ = to.send(RESIZE, 0, numbers.as_flattened());
                }
                Event::Resize => {}
                Event::Stop(signal, grace) => {
                    // A shell with a terminal does not end for others.
                    let signal = if terminal { "HUP" } else { signal };
                    let _ = to.send(SIGNAL, 1, signal.as_bytes());
                    if !std::mem::replace(&mut asked, true) {
                        let to = to.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(grace);
                            if to.is_running() {
                                let _ = to.send(SIGNAL, 1, b"KILL");
                            }
                        });
                    }
                }
            }
        }
    });
    if (command.terminal || command.stdin) && !line.stdin_over.load(Ordering::SeqCst) {
        let to = line.clone();
        std::thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut piece = [0; PIECE];
            while let Ok(count) = stdin.read(&mut piece) {
                if count == 0 || to.send(DATA, 0, &piece[..count]).is_err() {
                    break;
                }
            }
            let _ = to.send(STDIN_END, 0, &[]);
        });
    }

    let result = loop {
        match line.receive() {
            Ok((kind @ (DATA | STDERR), data)) => {
                let written = if kind == DATA {
                    let mut out = io::stdout().lock();
                    out.write_all(&data).and_then(|()| out.flush())
                } else {
                    io::stderr().lock().write_all(&data)
                };
                if let Err(e) = written {
                    break Err(format_err!("cannot pass the output on: {e}"));
                }
            }
            Ok((EXIT, data)) => match data[..] {
                [0, code, ..] => break Ok(code.into()),
                [_, signal, ..] => break Ok(128 + i32::from(signal)),
                _ => break Err(format_err!("the guest did not say how it ended")),
            },
            Ok((ERROR, text)) => {
                break Err(format_err!(
                    "{}",
                    String::from_utf8_lossy(&text).escape_debug()
                ));
            }
            Ok(_) => {}
            Err(e) => break Err(gone(e)),
        }
    };
    line.running.store(false, Ordering::SeqCst);
    line.stream.end();
    result
}

/// The code for a command that did not start, as shells have it, or for any other error of ours.
pub fn code_of(error: &str) -> u8 {
    let error = error.strip_prefix("kwtty: ").unwrap_or(error);
    match error.strip_prefix("exec ") {
        Some(e) if e.ends_with("No such file or directory") => 127,
        Some(e) if e.ends_with("Permission denied") => 126,
        _ => 125,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The guest's side of a command that is over before we say that it gets no input.
    struct Quick(Mutex<Vec<u8>>, AtomicBool);

    impl Stream for Quick {
        fn wait(&self) -> io::Result<()> {
            Ok(())
        }
        fn read_some(&self, dst: &mut [u8]) -> io::Result<usize> {
            let mut data = self.0.lock().unwrap();
            let count = data.len().min(dst.len());
            dst[..count].copy_from_slice(&data[..count]);
            data.drain(..count);
            Ok(count)
        }
        fn write_some(&self, src: &[u8]) -> io::Result<usize> {
            if self.1.swap(true, Ordering::SeqCst) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(src.len())
        }
        fn end(&self) {}
    }

    #[test]
    fn a_command_may_end_before_it_is_told_of_its_input() {
        let said = [
            frame(OPEN, 0, &[]).unwrap(),
            frame(EXIT, 0, &[0, 7]).unwrap(),
        ]
        .concat();
        let line = Arc::new(Line::new(
            Quick(Mutex::new(said), AtomicBool::new(false)),
            Rest::default(),
        ));
        let command = Command {
            program: vec!["true".into()],
            user: None,
            cwd: None,
            env: Vec::new(),
            terminal: false,
            stdin: false,
        };
        let size = || (80, 24);
        start(&line, &command, size).unwrap();
        let (_events, receiver) = channel();
        assert_eq!(run(line, &command, receiver, size).unwrap(), 7);
    }
}

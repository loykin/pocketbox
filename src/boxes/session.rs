//! A command in a box, for whoever started it: what goes in and out, signals, and how it ended. It
//! speaks with the terminal server of the guest, over a stream that may lead through another
//! process.

use crate::error::{ErrorKind, known};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unkernel_rs::VsockStream;
use wasmtime::{Result, bail, format_err};

/// The port of the terminal server, and what it is sent and sends.
pub const PORT: u32 = 1022;
pub const OPEN: u8 = 1;
pub const DATA: u8 = 2;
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
    pub stdin_over: bool,
    /// Which process of the guest it is; 0 if an older version paused it.
    #[serde(default)]
    pid: u32,
}

/// Makes one more connection with the same terminal server.
pub type Another<S> = Box<dyn Fn() -> Result<S> + Send + Sync>;

const FREE: u8 = 0;
const HELD: u8 = 1;
const OVER: u8 = 2;

/// A connection with the terminal server, that can be held and go on in another process.
pub struct Line<S> {
    pub stream: S,
    another: Another<S>,
    pid: AtomicU32,
    /// Whether it may have got input that it has not taken.
    had_input: AtomicBool,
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
    pub fn new(stream: S, another: Another<S>, rest: Rest) -> Self {
        Self {
            stream,
            another,
            pid: AtomicU32::new(rest.pid),
            had_input: AtomicBool::new(rest.pid != 0),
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

    /// Sends the command a signal. The guest reads it only after all input before it, which a
    /// command may never take: then it goes another way.
    fn signal(&self, name: &str) {
        let pid = self.pid.load(Ordering::SeqCst);
        let aside = pid != 0 && self.had_input.load(Ordering::SeqCst);
        if !(aside && (self.another)().is_ok_and(|stream| signal_aside(stream, pid, name))) {
            let _ = self.send(SIGNAL, 1, name.as_bytes());
        }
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

    /// Its command was started, and is about to be followed with `run`.
    pub fn set_running(&self) {
        self.running.store(true, Ordering::SeqCst);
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
            if !self.is_running() {
                bail!("its command has just ended");
            }
            if Instant::now() > end {
                bail!("its output is not being taken, and would be lost");
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        Ok(Rest {
            out: self.out.lock().unwrap().clone(),
            input,
            stdin_over: self.stdin_over.load(Ordering::SeqCst),
            pid: self.pid.load(Ordering::SeqCst),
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

/// A command for a box.
#[derive(Clone, Debug, Default)]
pub struct Command {
    /// None is the user's shell.
    pub program: Vec<String>,
    /// Who runs it, if not `user`.
    pub user: Option<String>,
    /// The folder it starts in, if not their home.
    pub cwd: Option<String>,
    /// Variables for it.
    pub env: Vec<(String, String)>,
    /// Whether it has a terminal, or else pipes.
    pub terminal: bool,
    /// Whether it gets input, if it has no terminal.
    pub stdin: bool,
}

impl Command {
    /// Adds what all commands of a box get and this one does not say.
    pub(crate) fn or(
        &mut self,
        env: &BTreeMap<String, String>,
        user: &Option<String>,
        workdir: &Option<String>,
    ) {
        for (name, value) in env {
            if !self.env.iter().any(|(given, _)| given == name) {
                self.env.push((name.clone(), value.clone()));
            }
        }
        if self.user.is_none() {
            self.user.clone_from(user);
        }
        if self.cwd.is_none() {
            self.cwd.clone_from(workdir);
        }
    }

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
            "root" | "0" => option(7, "root")?,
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

/// What happens to a command that runs, from outside.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    /// The command is to end: it gets this signal, such as `TERM`, and after this time `KILL`.
    Stop(&'static str, Duration),
    /// Its terminal has another size.
    Resize,
}

/// Starts the command.
pub fn start<S: Stream>(line: &Line<S>, command: &Command, size: fn() -> (u16, u16)) -> Result<()> {
    let open = command.encode(size())?;
    line.send(OPEN, 0, &open).map_err(gone)?;
    loop {
        match line.receive().map_err(gone)? {
            (OPEN, data) => {
                line.pid.store(pid_of(&data), Ordering::SeqCst);
                break;
            }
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

/// The process of a command, from what the guest says when it has started.
pub fn pid_of(opened: &[u8]) -> u32 {
    opened
        .get(6..10)
        .map_or(0, |pid| u32::from_le_bytes(pid.try_into().unwrap()))
}

/// Sends the process `pid` of the guest a signal with a command of its own, on a new connection.
/// Says whether that worked.
pub fn signal_aside<S: Stream>(stream: S, pid: u32, name: &str) -> bool {
    let line = Line::new(stream, Box::new(|| bail!("one is enough")), Rest::default());
    let kill = format!("kill -s {name} {pid}");
    let command = Command {
        program: ["sh", "-c", &kill].map(String::from).into(),
        user: Some("root".into()),
        ..Command::default()
    };
    let done = start(&line, &command, || (80, 24)).is_ok()
        && loop {
            match line.receive() {
                Ok((EXIT, data)) => break data.starts_with(&[0, 0]),
                Ok((ERROR, _)) | Err(_) => break false,
                Ok(_) => {}
            }
        };
    line.stream.end();
    done
}

fn gone(e: io::Error) -> wasmtime::Error {
    known(
        ErrorKind::Stopped,
        format!("the box was stopped or paused: {e}"),
    )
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

/// Where the output goes: whether it is that for errors, and what there is.
pub type Output<'a> = dyn FnMut(bool, &[u8]) -> io::Result<()> + 'a;

/// Connects `input` and `output` with the command until it ends, and says with what, as shells do.
/// A thread may wait for more input after that.
pub fn run<S: Stream>(
    line: Arc<Line<S>>,
    command: &Command,
    input: Box<dyn Read + Send>,
    output: &mut Output,
    events: Receiver<Event>,
    size: fn() -> (u16, u16),
) -> Result<i32> {
    line.set_running();
    let (to, terminal) = (line.clone(), command.terminal);
    std::thread::spawn(move || {
        // This may wait behind input, and signals must not wait for it.
        let (resized, sizes) = channel();
        if terminal {
            let to = to.clone();
            std::thread::spawn(move || {
                for () in sizes {
                    let (columns, rows) = size();
                    let numbers = [rows, columns, 0, 0].map(u16::to_le_bytes);
                    let _ = to.send(RESIZE, 0, numbers.as_flattened());
                }
            });
        }
        let mut asked = false;
        for event in events {
            match event {
                Event::Resize => {
                    let _ = resized.send(());
                }
                Event::Stop(signal, grace) => {
                    // A shell with a terminal does not end for others.
                    let signal = if terminal { "HUP" } else { signal };
                    to.signal(signal);
                    if signal != "KILL" && !std::mem::replace(&mut asked, true) {
                        // Nothing of the box is kept longer than it is there.
                        let to = Arc::downgrade(&to);
                        std::thread::spawn(move || {
                            std::thread::sleep(grace);
                            if let Some(to) = to.upgrade()
                                && to.is_running()
                            {
                                to.signal("KILL");
                            }
                        });
                    }
                }
            }
        }
    });
    if (command.terminal || command.stdin) && !line.stdin_over.load(Ordering::SeqCst) {
        let to = Arc::downgrade(&line);
        std::thread::spawn(move || {
            let mut input = input;
            let mut piece = [0; PIECE];
            while let Ok(count) = input.read(&mut piece) {
                let Some(to) = to.upgrade() else { return };
                to.had_input.store(true, Ordering::SeqCst);
                if count == 0 || to.send(DATA, 0, &piece[..count]).is_err() {
                    break;
                }
            }
            if let Some(to) = to.upgrade() {
                let _ = to.send(STDIN_END, 0, &[]);
            }
        });
    }

    let result = loop {
        match line.receive() {
            Ok((kind @ (DATA | STDERR), data)) => {
                if let Err(e) = output(kind == STDERR, &data) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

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
            Box::new(|| bail!("there is one only")),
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
        let input = Box::new(io::empty());
        let code = run(line, &command, input, &mut |_, _| Ok(()), receiver, size);
        assert_eq!(code.unwrap(), 7);
    }
}

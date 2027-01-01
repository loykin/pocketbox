//! How other processes get at a box that runs: the one that has it listens on this computer only,
//! and has what one needs to know to be let in in a file that only its user can read.

use super::hex;
use super::qcow2::Free;
use super::session::{
    Another, DATA, Event, OPEN, PORT, SIGNAL, frame, pid_of, read_frame, signal_aside,
};
use crate::error::{ErrorKind, known};
use pocketbox_host::{Driver, files};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use unkernel_rs::{Vm, VsockStream};
use wasmtime::{Result, bail, format_err};

const PATIENCE: Duration = Duration::from_secs(5);
const MAX_LINE: usize = 1 << 16;

/// What there is to know about a box that runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub struct RunInfo {
    /// The process it runs in.
    pub pid: u32,
    /// In seconds since 1970.
    pub(super) since: u64,
    /// What it was started for; nothing is a shell.
    pub command: Vec<String>,
    /// The folder of the host at /work.
    pub work: Option<PathBuf>,
    /// What it can connect to.
    pub allow_hosts: Vec<String>,
    /// The ports of this computer that lead into it.
    pub publish: Vec<String>,
    /// For the commands of others in it.
    #[serde(default)]
    pub(super) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) user: Option<String>,
    #[serde(default)]
    pub(super) workdir: Option<String>,
}

impl RunInfo {
    /// When it was started.
    pub fn since(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(self.since)
    }
}

/// What the file says: where to knock, and what to say.
#[derive(Serialize, Deserialize)]
struct Key {
    port: u16,
    secret: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Request {
    Status,
    /// To end within so many milliseconds. The connection ends with the box.
    Stop(u64),
    /// Answered with a line that says what went wrong, or nothing.
    Pause,
    /// From the answer on it is a connection with the terminal server.
    Session,
}

fn door_file(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    let name = hex(&Sha256::digest(path.as_os_str().as_encoded_bytes()));
    let dir = crate::places::data_dir()?.join("running");
    Ok(dir.join(&name[..32]).with_extension("json"))
}

/// What a run that was killed leaves. Gone with the test.
#[cfg(test)]
pub(super) struct Left(PathBuf);

#[cfg(test)]
impl Left {
    pub fn by(path: &Path) -> Self {
        let file = door_file(path).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let key = Key {
            port: 1,
            secret: question(),
        };
        std::fs::write(&file, serde_json::to_vec(&key).unwrap()).unwrap();
        Self(file)
    }

    pub fn is_there(&self) -> bool {
        self.0.exists()
    }
}

#[cfg(test)]
impl Drop for Left {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Shows that one knows the secret, without saying it: who listens there may be somebody else by
/// now.
fn proof(secret: &str, question: &str, who: &str) -> String {
    hex(&Sha256::digest(format!("{who} {question} {secret}")))
}

fn question() -> String {
    let mut bytes = [0; 32];
    unkernel_rs::sandbox::fill_random(&mut bytes);
    hex(&bytes)
}

fn read_line(stream: &mut impl Read) -> io::Result<String> {
    let mut line = Vec::new();
    // Not more than the line: what follows is for others.
    let mut byte = [0];
    while line.len() < MAX_LINE {
        stream.read_exact(&mut byte)?;
        match byte[0] {
            b'\n' => return String::from_utf8(line).map_err(|_| io::ErrorKind::InvalidData.into()),
            byte => line.push(byte),
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn write_line(stream: &mut impl Write, line: &str) -> io::Result<()> {
    stream.write_all(format!("{line}\n").as_bytes())
}

/// Connects to the terminal server, which is there soon after the start.
pub fn connect(vm: &Vm) -> Result<VsockStream> {
    connect_unless(vm, || false)
}

/// Gives up when the machine was `stopped` by somebody else.
pub(crate) fn connect_unless(vm: &Vm, stopped: impl Fn() -> bool) -> Result<VsockStream> {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        match vm.vsock_connect(PORT, Duration::from_secs(30)) {
            Ok(stream) => return Ok(stream),
            Err(_) if stopped() => {
                return Err(known(ErrorKind::Stopped, "the machine was stopped"));
            }
            Err(e) if Instant::now() > end => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// How to connect once more, as long as the machine is there.
pub(crate) fn another(vm: &Arc<Vm>) -> Another<VsockStream> {
    let vm = Arc::downgrade(vm);
    Box::new(move || {
        let vm = vm.upgrade().ok_or_else(|| format_err!("it is gone"))?;
        vm.vsock_connect(PORT, PATIENCE)
    })
}

/// A command of somebody else.
struct Guest {
    to: Mutex<VsockStream>,
    another: Another<VsockStream>,
    /// 0 until it runs.
    pid: AtomicU32,
    had_input: AtomicBool,
}

impl Guest {
    /// Not behind input that it may never take, as for our own command.
    fn signal(&self, name: &str) {
        let pid = self.pid.load(Ordering::SeqCst);
        let aside = pid != 0 && self.had_input.load(Ordering::SeqCst);
        if aside && (self.another)().is_ok_and(|stream| signal_aside(stream, pid, name)) {
            return;
        }
        if let Ok(frame) = frame(SIGNAL, 1, name.as_bytes()) {
            let _ = self.to.lock().unwrap().write_all(&frame);
        }
    }
}

/// The commands of others in the box.
#[derive(Default)]
struct Guests {
    streams: Mutex<Streams>,
    changed: Condvar,
}

#[derive(Default)]
struct Streams {
    next: u64,
    to: HashMap<u64, Arc<Guest>>,
    /// No more are let in: the box is about to stop, and whoever comes starts it again.
    closed: bool,
}

impl Guests {
    fn signal(&self, signal: &str) {
        let all: Vec<_> = self.streams.lock().unwrap().to.values().cloned().collect();
        for guest in all {
            guest.signal(signal);
        }
    }
}

/// Keeps the box as it is now and ends its run.
pub type Pause = dyn Fn() -> Result<()> + Send + Sync;

/// What those need who get at the box, as long as it is there.
#[derive(Clone)]
struct Inside {
    vm: Arc<Vm>,
    pause: Arc<Pause>,
}

/// Those who wait until the box is gone. None: it is.
type Waiting = Mutex<Option<Vec<TcpStream>>>;

struct Door {
    port: u16,
    secret: String,
    info: RunInfo,
    events: Mutex<Option<Sender<Event>>>,
    guests: Guests,
    inside: Mutex<Option<Inside>>,
    waiting: Waiting,
}

/// While there is one, others can get at the box.
pub struct Host {
    file: PathBuf,
    door: Arc<Door>,
}

impl Host {
    pub fn new(
        path: &Path,
        vm: Arc<Vm>,
        info: RunInfo,
        events: Sender<Event>,
        pause: Arc<Pause>,
    ) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let key = Key {
            port: listener.local_addr()?.port(),
            secret: question(),
        };
        let file = door_file(path)?;
        let dir = file.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        new.write_all(&serde_json::to_vec(&key)?)?;
        files::replace(new, &file, Duration::from_secs(2))?;
        let door = Arc::new(Door {
            port: key.port,
            secret: key.secret,
            info,
            events: Mutex::new(Some(events)),
            guests: Guests::default(),
            inside: Mutex::new(Some(Inside { vm, pause })),
            waiting: Mutex::new(Some(Vec::new())),
        });
        let there = door.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if there.waiting.lock().unwrap().is_none() {
                    return;
                }
                let door = there.clone();
                std::thread::spawn(move || {
                    let _ = answer(stream, &door);
                });
            }
        });
        Ok(Self { file, door })
    }

    /// Asks the commands of others to end, too.
    pub fn stop(&self, grace: Duration) {
        self.door.guests.signal("TERM");
        // A shell with a terminal ends only with this.
        self.door.guests.signal("HUP");
        let door = self.door.clone();
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            door.guests.signal("KILL");
        });
    }

    /// Waits for the commands of others, and lets no more in. If there are some, it calls `waits`.
    pub fn close(&self, waits: impl FnOnce()) {
        let guests = &self.door.guests;
        let mut streams = guests.streams.lock().unwrap();
        if !streams.to.is_empty() {
            waits();
        }
        while !streams.to.is_empty() {
            streams = guests.changed.wait(streams).unwrap();
        }
        streams.closed = true;
    }

    /// Lets go of the VM, and nobody finds it any more. This is to be before its file is free:
    /// the next one who has that is found in the same way.
    pub fn leave(&self) {
        // If ours was renamed, another box may run where it was, and be the one that is found.
        let found = std::fs::read(&self.file).ok();
        let found = found.and_then(|key| serde_json::from_slice::<Key>(&key).ok());
        if found.is_some_and(|key| key.secret == self.door.secret) {
            let _ = std::fs::remove_file(&self.file);
        }
        self.door.inside.lock().unwrap().take();
        self.door.events.lock().unwrap().take();
    }

    /// The box is gone, for those who wait for that.
    pub fn forget(&self) {
        let waiting = self.door.waiting.lock().unwrap().take();
        for stream in waiting.into_iter().flatten() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        // So that the listener sees it, too.
        let address = (Ipv4Addr::LOCALHOST, self.door.port).into();
        let _ = TcpStream::connect_timeout(&address, PATIENCE);
    }
}

/// Returns when the box is gone, or whoever has the other end.
fn wait(mut stream: TcpStream, waiting: &Waiting) -> Result<()> {
    if let Some(waiting) = &mut *waiting.lock().unwrap() {
        waiting.push(stream.try_clone()?);
    } else {
        return Ok(());
    }
    let _ = stream.read(&mut [0]);
    Ok(())
}

fn answer(mut stream: TcpStream, door: &Door) -> Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    let asked = read_line(&mut stream)?;
    let ours = question();
    let shown = proof(&door.secret, &asked, "host");
    write_line(&mut stream, &format!("{ours} {shown}"))?;
    if read_line(&mut stream)? != proof(&door.secret, &ours, "user") {
        return Ok(());
    }
    let request = serde_json::from_str(&read_line(&mut stream)?)?;
    if let Request::Session = request {
        return pass(stream, door);
    }
    write_line(&mut stream, &serde_json::to_string(&door.info)?)?;
    stream.set_read_timeout(None)?;
    if let Request::Stop(millis) = request {
        let stop = Event::Stop("TERM", Duration::from_millis(millis));
        if let Some(events) = &*door.events.lock().unwrap() {
            let _ = events.send(stop);
        }
        wait(stream, &door.waiting)?;
    } else if let Request::Pause = request {
        let Some(inside) = door.inside.lock().unwrap().clone() else {
            return Ok(());
        };
        let error = (inside.pause)().err();
        let error = error.map(|e| format!("{e:#}").replace('\n', " "));
        let written = write_line(&mut stream, &error.unwrap_or_default());
        // The box waits for this before it is gone.
        drop(inside);
        written?;
        wait(stream, &door.waiting)?;
    }
    Ok(())
}

/// Connects somebody with the terminal server.
fn pass(mut stream: TcpStream, door: &Door) -> Result<()> {
    let guests = &door.guests;
    let (mut guest, another) = {
        let Some(inside) = door.inside.lock().unwrap().clone() else {
            return Ok(());
        };
        (connect(&inside.vm)?, another(&inside.vm))
    };
    let to = Arc::new(Guest {
        to: Mutex::new(guest.clone()),
        another,
        pid: AtomicU32::new(0),
        had_input: AtomicBool::new(false),
    });
    let id = {
        let mut streams = guests.streams.lock().unwrap();
        if streams.closed {
            return Ok(());
        }
        streams.next += 1;
        let id = streams.next;
        streams.to.insert(id, to.clone());
        id
    };
    let both = || -> Result<()> {
        write_line(&mut stream, &serde_json::to_string(&door.info)?)?;
        stream.set_read_timeout(None)?;
        let mut from = stream.try_clone()?;
        let one = to.clone();
        std::thread::spawn(move || {
            // Whole frames, as ours may come between them.
            while let Ok((kind, flags, data)) = read_frame(&mut from) {
                if kind == DATA {
                    to.had_input.store(true, Ordering::SeqCst);
                }
                let sent = frame(kind, flags, &data)
                    .is_ok_and(|frame| to.to.lock().unwrap().write_all(&frame).is_ok());
                if !sent {
                    break;
                }
            }
            // Nobody is there any more, so the guest ends the command.
            to.to.lock().unwrap().close();
        });
        // The first thing it says is that the command runs, or why not.
        let (kind, flags, data) = read_frame(&mut guest)?;
        if kind == OPEN {
            one.pid.store(pid_of(&data), Ordering::SeqCst);
        }
        stream.write_all(&frame(kind, flags, &data)?)?;
        io::copy(&mut guest, &mut stream)?;
        Ok(())
    };
    let result = both();
    guest.close();
    let _ = stream.shutdown(Shutdown::Both);
    guests.streams.lock().unwrap().to.remove(&id);
    guests.changed.notify_all();
    result
}

/// Deletes what one that was killed left, so that nobody asks there. Only for who has the file of the
/// box, or it would be that of a run. A box is as good with it, so it does not matter if it stays.
pub fn forget_door(path: &Path) {
    if let Ok(file) = door_file(path) {
        let _ = std::fs::remove_file(file);
    }
}

fn no_answer(path: &Path) -> wasmtime::Error {
    let why = format!(
        "{} is in use, but who has it does not answer",
        path.display()
    );
    known(ErrorKind::Busy, why)
}

fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Asks the process that has the box. None if it does not run, or whoever has it does not let us in.
/// It is an error if that cannot be found out.
///
/// Whether there is somebody to ask is for the lock to say: to ask where nobody is can take long.
fn ask(
    driver: &dyn Driver,
    path: &Path,
    request: &Request,
) -> Result<Option<(TcpStream, RunInfo)>> {
    if let Some(_free) = Free::take(driver, path, Duration::ZERO)? {
        forget_door(path);
        return Ok(None);
    }
    let Ok(door) = std::fs::read(door_file(path)?) else {
        return Ok(None);
    };
    let Ok(door) = serde_json::from_slice::<Key>(&door) else {
        return Ok(None);
    };
    let mut stream = match driver.connect(door.port, PATIENCE) {
        Ok(Some(stream)) => stream,
        Ok(None) => return Ok(None),
        // Who had the file may only have looked at it, and there is nobody where we asked.
        Err(_) if Free::take(driver, path, Duration::ZERO)?.is_some() => return Ok(None),
        Err(_) => return Err(no_answer(path)),
    };
    let talk = || -> Result<(TcpStream, RunInfo)> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(PATIENCE))?;
        let ours = question();
        write_line(&mut stream, &ours)?;
        let line = read_line(&mut stream)?;
        let (asked, shown) = line
            .split_once(' ')
            .ok_or_else(|| format_err!("not a box"))?;
        if shown != proof(&door.secret, &ours, "host") {
            bail!("not this box");
        }
        write_line(&mut stream, &proof(&door.secret, asked, "user"))?;
        write_line(&mut stream, &serde_json::to_string(request)?)?;
        // The guest may be starting.
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let info = serde_json::from_str(&read_line(&mut stream)?)?;
        stream.set_read_timeout(None)?;
        Ok((stream, info))
    };
    match talk() {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.downcast_ref().is_some_and(timed_out) => Err(no_answer(path)),
        // It is somebody else, or it ended meanwhile.
        Err(_) => Ok(None),
    }
}

pub fn status(driver: &dyn Driver, path: &Path) -> Result<Option<RunInfo>> {
    Ok(ask(driver, path, &Request::Status)?.map(|(_, info)| info))
}

pub fn session(driver: &dyn Driver, path: &Path) -> Result<Option<(TcpStream, RunInfo)>> {
    ask(driver, path, &Request::Session)
}

/// Whether it ran. It is paused when this returns.
pub fn pause(driver: &dyn Driver, path: &Path) -> Result<bool> {
    let Some((mut stream, _)) = ask(driver, path, &Request::Pause)? else {
        return Ok(false);
    };
    let error = read_line(&mut stream).map_err(|_| format_err!("the box ended meanwhile"))?;
    if !error.is_empty() {
        bail!("{error}");
    }
    let _ = stream.read(&mut [0]);
    Ok(true)
}

/// Whether it ran. It does not any more when this returns.
pub fn stop(driver: &dyn Driver, path: &Path, grace: Duration) -> Result<bool> {
    let Some((mut stream, _)) = ask(driver, path, &Request::Stop(grace.as_millis() as u64))? else {
        return Ok(false);
    };
    // The guest needs some seconds of its own at most.
    stream.set_read_timeout(Some(grace + Duration::from_secs(20)))?;
    match stream.read(&mut [0]) {
        Err(e) if timed_out(&e) => {
            bail!("{} does not stop", path.display())
        }
        _ => Ok(true),
    }
}

//! A Linux to use from a program: start it, run commands in it, connect to its ports.
//!
//! ```no_run
//! # fn main() -> pocketbox::Result<()> {
//! use pocketbox::Machine;
//! use std::time::Duration;
//!
//! let web = Machine::open("web.qcow2").temporary().publish(80).start()?;
//! let server = web.command(["httpd", "-f", "-h", "/srv"]).user("root").spawn()?;
//! web.wait_for_port(80, Duration::from_secs(10))?;
//! let address = ("127.0.0.1", web.port(80)?);
//! let listing = web.run(["ls", "/srv"])?.success()?.text();
//! # Ok(()) }
//! ```

use crate::Error;
use crate::boxes::session::{self, Event, Line};
use crate::boxes::{ALL_HOSTS, Open, Settings, control};
use crate::error::{ErrorKind, known, outside};
use std::io::{self, Cursor};
use std::net::{Ipv4Addr, TcpListener};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use unkernel_rs::{MountSpec, PortForward, Vm, VmConfig, VsockStream};
use wasmtime::{Result, bail, format_err};

/// How a [`Machine`] is to start.
#[derive(Clone, Default)]
#[must_use]
pub struct Start {
    file: Option<PathBuf>,
    temporary: bool,
    trust: bool,
    memory: Option<u32>,
    cpus: Option<u32>,
    hosts: Vec<String>,
    /// The port of this computer, if it is to be a certain one, and that in the machine.
    ports: Vec<(Option<u16>, u16)>,
    mounts: Vec<MountSpec>,
}

impl Start {
    /// Forgets at the end what was changed in the box. Its file is only read, so that many
    /// machines can start from it at the same time.
    pub fn temporary(mut self) -> Self {
        self.temporary = true;
        self
    }

    /// Lets the box have the hosts and ports it asks for in its file, though the user of this
    /// computer did not allow them. Whoever made the box may have asked for anything.
    pub fn trust(mut self) -> Self {
        self.trust = true;
        self
    }

    /// Memory in MiB, 48 to 2048, instead of what the box has, or of 1024.
    pub fn memory(mut self, mib: u32) -> Self {
        self.memory = Some(mib);
        self
    }

    /// Processors, instead of what the box has, or of 4.
    pub fn cpus(mut self, count: u32) -> Self {
        self.cpus = Some(count);
        self
    }

    /// Lets it connect to this host and those under it.
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.hosts.push(host.into());
        self
    }

    /// Lets it connect to the whole internet.
    pub fn allow_internet(self) -> Self {
        self.allow_host(ALL_HOSTS)
    }

    /// Leads a free port of this computer to `port` in the machine. [`Machine::port`] tells which.
    pub fn publish(mut self, port: u16) -> Self {
        self.ports.push((None, port));
        self
    }

    /// Leads the port `from` of this computer to `port` in the machine.
    pub fn publish_at(mut self, from: u16, port: u16) -> Self {
        self.ports.push((Some(from), port));
        self
    }

    /// Shows a folder of this computer in the machine, which can change it.
    pub fn share(self, folder: impl Into<PathBuf>, at: impl Into<String>) -> Self {
        self.mount(folder.into(), at.into(), false)
    }

    /// Shows a folder of this computer in the machine, which cannot change it.
    pub fn share_read_only(self, folder: impl Into<PathBuf>, at: impl Into<String>) -> Self {
        self.mount(folder.into(), at.into(), true)
    }

    fn mount(mut self, host_path: PathBuf, guest_path: String, read_only: bool) -> Self {
        self.mounts.push(MountSpec {
            host_path,
            guest_path,
            read_only,
            copy_on_write: false,
        });
        self
    }

    /// Starts it, and returns when it can run commands.
    pub fn start(self) -> crate::Result<Machine> {
        outside(|| self.start_it())
    }

    fn start_it(self) -> Result<Machine> {
        crate::prepare();
        let open = match &self.file {
            Some(file) if self.temporary => Some(Open::temporary(file)?),
            Some(file) => Some(Open::new(file)?),
            None => None,
        };
        let mut settings = Settings::default();
        if let (Some(open), Some(file)) = (&open, &self.file) {
            settings.clone_from(&open.settings);
            let new = open.not_allowed(&settings)?;
            if !self.trust && !new.is_empty() {
                let why = format!(
                    "{} wants the network ({}), which was not allowed on this computer yet",
                    file.display(),
                    new.join(", ").escape_default()
                );
                return Err(known(ErrorKind::NotAllowed, why));
            }
        }
        settings.mem = self.memory.or(settings.mem);
        settings.cpus = self.cpus.or(settings.cpus);
        settings.allow_hosts.extend(self.hosts);

        let mut ports = Vec::new();
        for text in &settings.publish {
            let port = PortForward::parse(text).map_err(|e| format_err!("{e}"))?;
            if self
                .ports
                .iter()
                .any(|(_, guest)| *guest == port.guest_port)
            {
                continue;
            }
            // Many of these can run at the same time, and only one could have that port.
            ports.push((port, self.temporary));
        }
        for (from, guest_port) in self.ports {
            let port = PortForward {
                host_ip: Ipv4Addr::LOCALHOST,
                host_port: from.unwrap_or(0),
                guest_port,
            };
            ports.push((port, from.is_none()));
        }
        // They make sure that there is a network, without a way out.
        settings.publish = ports
            .iter()
            .map(|(port, _)| format!("0:{}", port.guest_port))
            .collect();
        let mut cfg = settings.vm_config()?;
        cfg.mounts = self.mounts;
        cfg.disks = open.as_ref().map(|open| open.disks.clone());
        let (vm, ports) = boot(cfg, ports)?;
        let machine = Machine {
            inside: Mutex::new(Some((Arc::new(vm), open))),
            ports,
        };
        // It is there when this is.
        machine.connect()?.close();
        Ok(machine)
    }
}

/// With a free port for those that are to get one.
fn boot(mut cfg: VmConfig, mut ports: Vec<(PortForward, bool)>) -> Result<(Vm, Vec<(u16, u16)>)> {
    let mut tries = 0;
    loop {
        // All at once, so that they differ.
        let mut free = Vec::new();
        for (port, _) in ports.iter_mut().filter(|(_, any)| *any) {
            let listener = TcpListener::bind((port.host_ip, 0))?;
            port.host_port = listener.local_addr()?.port();
            free.push(listener);
        }
        drop(free);
        cfg.net.port_forwards = ports.iter().map(|(port, _)| port.clone()).collect();
        match Vm::boot(cfg.clone()) {
            Ok(vm) => {
                let ports = ports.iter().map(|(p, _)| (p.guest_port, p.host_port));
                return Ok((vm, ports.collect()));
            }
            // Somebody was faster. This is the first thing a VM does.
            Err(e)
                if tries < 20
                    && ports.iter().any(|(_, any)| *any)
                    && (e.downcast_ref::<io::Error>())
                        .is_some_and(|e| e.kind() == io::ErrorKind::AddrInUse) =>
            {
                tries += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A Linux that runs in this process, until it is stopped or dropped.
pub struct Machine {
    inside: Mutex<Option<(Arc<Vm>, Option<Open>)>>,
    /// In the machine, and on this computer.
    ports: Vec<(u16, u16)>,
}

impl Machine {
    /// One with the box in `file`, which `pocketbox new` or [`crate::boxes::create`] made. What
    /// changes in it stays, unless it is [`temporary`](Start::temporary).
    pub fn open(file: impl Into<PathBuf>) -> Start {
        Start {
            file: Some(file.into()),
            ..Start::default()
        }
    }

    /// One with nothing but the Linux of pocketbox. Its files are in its memory.
    pub fn plain() -> Start {
        Start::default()
    }

    fn connect(&self) -> Result<VsockStream> {
        let vm = self.inside.lock().unwrap().as_ref().map(|i| i.0.clone());
        let stopped = || self.inside.lock().unwrap().is_none();
        match vm {
            Some(vm) => control::connect_unless(&vm, stopped),
            None => Err(known(ErrorKind::Stopped, "the machine was stopped")),
        }
    }

    /// The port of this computer that leads to `port` in the machine.
    pub fn port(&self, port: u16) -> crate::Result<u16> {
        let found = self.ports.iter().find(|(guest, _)| *guest == port);
        found
            .map(|(_, host)| *host)
            .ok_or_else(|| Error::other(format!("port {port} of the machine is not published")))
    }

    /// Runs a command until it ends. The first part is the program.
    pub fn run<S: Into<String>>(
        &self,
        parts: impl IntoIterator<Item = S>,
    ) -> crate::Result<Output> {
        self.command(parts).output()
    }

    /// A command to run, of which more is to be said.
    pub fn command<S: Into<String>>(&self, parts: impl IntoIterator<Item = S>) -> Command<'_> {
        Command {
            machine: self,
            input: None,
            timeout: None,
            command: session::Command {
                program: parts.into_iter().map(Into::into).collect(),
                user: None,
                cwd: None,
                env: Vec::new(),
                terminal: false,
                stdin: false,
            },
        }
    }

    /// Waits until a program in the machine listens on `port`, where others can reach it.
    pub fn wait_for_port(&self, port: u16, timeout: Duration) -> crate::Result<()> {
        // Not one that listens for the machine itself only.
        let script = format!(
            "until cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | \
             grep -v -e ': 0100007F:' -e ': 0\\{{24\\}}01000000:' | \
             grep -q ':{port:04X} 0*:0000 0A '; do sleep 0.05; done"
        );
        let waited = self.command(["sh", "-c", &script]).timeout(timeout);
        outside(|| match waited.wait()? {
            Some(output) => Ok(output.success().map(drop)?),
            None => {
                let why =
                    format!("nothing listens on port {port} of the machine after {timeout:?}");
                Err(known(ErrorKind::TimedOut, why))
            }
        })
    }

    /// Runs a command again and again until it succeeds.
    pub fn wait_for<S: Into<String>>(
        &self,
        parts: impl IntoIterator<Item = S>,
        timeout: Duration,
    ) -> crate::Result<()> {
        let parts = parts.into_iter().map(Into::into).collect();
        outside(|| self.try_until(parts, timeout))
    }

    fn try_until(&self, parts: Vec<String>, timeout: Duration) -> Result<()> {
        let end = Instant::now() + timeout;
        let mut last = String::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let done = self.command(parts.clone()).timeout(left).wait()?;
            match done {
                Some(output) if output.code == 0 => return Ok(()),
                Some(output) => last = format!(": {}", output.errors().trim()),
                None => {}
            }
            if Instant::now() >= end {
                let parts = parts.join(" ");
                let why = format!("{parts} does not succeed after {timeout:?}{last}");
                return Err(known(ErrorKind::TimedOut, why));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Stops it and all that runs in it, also for other threads that wait for that. Then the file
    /// of its box is complete, and free.
    pub fn stop(&self) -> crate::Result<()> {
        let Some((vm, open)) = self.inside.lock().unwrap().take() else {
            return Ok(());
        };
        vm.shutdown();
        match open {
            Some(open) => {
                let closed = open.close();
                Arc::new(open).drop_with(vm);
                closed
            }
            None => Ok(()),
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// A command for a [`Machine`]. It runs as the user `user` in their home, and gets no input.
#[must_use]
pub struct Command<'a> {
    machine: &'a Machine,
    command: session::Command,
    input: Option<Vec<u8>>,
    timeout: Option<Duration>,
}

impl Command<'_> {
    /// Who runs it, such as `root`.
    pub fn user(mut self, name: impl Into<String>) -> Self {
        self.command.user = Some(name.into());
        self
    }

    /// The folder it starts in.
    pub fn folder(mut self, path: impl Into<String>) -> Self {
        self.command.cwd = Some(path.into());
        self
    }

    /// A variable of its environment.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.command.env.push((name.into(), value.into()));
        self
    }

    /// What it reads from its standard input.
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = Some(bytes.into());
        self
    }

    /// Kills it if [`output`](Self::output) has to wait longer than this.
    pub fn timeout(mut self, time: Duration) -> Self {
        self.timeout = Some(time);
        self
    }

    /// Runs it until it ends.
    pub fn output(self) -> crate::Result<Output> {
        let (name, timeout) = (self.command.program.join(" "), self.timeout);
        outside(|| {
            self.wait()?.ok_or_else(|| {
                let timeout = timeout.unwrap_or_default();
                let why = format!("{name} did not end within {timeout:?}");
                known(ErrorKind::TimedOut, why)
            })
        })
    }

    /// None if it took too long.
    fn wait(self) -> Result<Option<Output>> {
        let timeout = self.timeout;
        let process = self.spawn()?;
        let Some(timeout) = timeout else {
            return Ok(Some(process.wait()?));
        };
        let done = process.wait_timeout(timeout)?;
        if done.is_none() {
            process.kill();
            let _ = process.wait_timeout(Duration::from_secs(5));
        }
        Ok(done)
    }

    /// Starts it, and lets it run while the program goes on.
    pub fn spawn(self) -> crate::Result<Process> {
        outside(|| self.spawn_it())
    }

    fn spawn_it(self) -> Result<Process> {
        let Self {
            machine,
            mut command,
            input,
            ..
        } = self;
        if command.program.is_empty() {
            bail!("there is no command to run");
        }
        command.stdin = input.is_some();
        let line = Arc::new(Line::new(machine.connect()?, Default::default()));
        let size = || (80, 24);
        session::start(&line, &command, size)?;
        let shared = Arc::new(Shared::default());
        let (signals, events) = channel();
        {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut output = |errors: bool, bytes: &[u8]| {
                    let said = &mut *shared.said.lock().unwrap();
                    let to = if errors {
                        &mut said.errors
                    } else {
                        &mut said.output
                    };
                    to.bytes.extend(bytes);
                    shared.more.notify_all();
                    Ok(())
                };
                let input = Box::new(Cursor::new(input.unwrap_or_default()));
                let run = || session::run(line, &command, input, &mut output, events, size);
                // Whoever waits is always told.
                let end = catch_unwind(AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err(format_err!("the connection to it broke")));
                let end = outside(|| end).map_err(|e| (e.kind(), format!("{e:#}")));
                shared.said.lock().unwrap().end = Some(end);
                shared.more.notify_all();
            });
        }
        Ok(Process { shared, signals })
    }
}

/// A command that runs in a [`Machine`]. It goes on if this is dropped, until the machine stops.
pub struct Process {
    shared: Arc<Shared>,
    signals: Sender<Event>,
}

/// What a command says, and who waits for more.
#[derive(Default)]
struct Shared {
    said: Mutex<Said>,
    more: Condvar,
}

#[derive(Default)]
struct Said {
    output: Unread,
    errors: Unread,
    /// Its exit status, or why there is none, once it is over.
    end: Option<Result<i32, (ErrorKind, String)>>,
}

/// What nobody has read yet.
#[derive(Default)]
struct Unread {
    bytes: Vec<u8>,
    /// Those before are read.
    from: usize,
}

impl Unread {
    fn left(&self) -> &[u8] {
        &self.bytes[self.from..]
    }

    fn read(&mut self, to: &mut [u8]) -> usize {
        let count = to.len().min(self.left().len());
        to[..count].copy_from_slice(&self.left()[..count]);
        self.from += count;
        // Not each time, which would move all the rest for every little piece.
        if self.from > self.bytes.len() / 2 {
            self.bytes.drain(..self.from);
            self.from = 0;
        }
        count
    }

    fn take(&mut self) -> Vec<u8> {
        let Self { mut bytes, from } = std::mem::take(self);
        bytes.drain(..from);
        bytes
    }
}

impl Process {
    /// What it has written to its output so far, without what was [`read`](Self::read).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(self.shared.said.lock().unwrap().output.left()).into()
    }

    /// What it has written to its output for errors so far, as [`text`](Self::text).
    pub fn errors(&self) -> String {
        String::from_utf8_lossy(self.shared.said.lock().unwrap().errors.left()).into()
    }

    /// Waits for output and takes it from what is kept here. 0 is its end.
    pub fn read(&self, to: &mut [u8]) -> usize {
        self.take(to, |said| &mut said.output)
    }

    /// As [`read`](Self::read), of its output for errors.
    pub fn read_errors(&self, to: &mut [u8]) -> usize {
        self.take(to, |said| &mut said.errors)
    }

    fn take(&self, to: &mut [u8], which: fn(&mut Said) -> &mut Unread) -> usize {
        let said = self.shared.said.lock().unwrap();
        let nothing = |said: &mut Said| said.end.is_none() && which(said).left().is_empty();
        let mut said = self.shared.more.wait_while(said, nothing).unwrap();
        which(&mut said).read(to)
    }

    /// Asks it to end (SIGTERM), and kills it if it does not within `grace`.
    pub fn stop(&self, grace: Duration) {
        let _ = self.signals.send(Event::Stop("TERM", grace));
    }

    /// Ends it at once.
    pub fn kill(&self) {
        let _ = self.signals.send(Event::Stop("KILL", Duration::ZERO));
    }

    /// Waits until it ends, and returns what was not read of its output.
    pub fn wait(&self) -> crate::Result<Output> {
        let said = self.shared.said.lock().unwrap();
        let runs = |said: &mut Said| said.end.is_none();
        Self::ended(&mut self.shared.more.wait_while(said, runs).unwrap())
    }

    /// None if it still runs after `time`.
    pub fn wait_timeout(&self, time: Duration) -> crate::Result<Option<Output>> {
        let said = self.shared.said.lock().unwrap();
        let runs = |said: &mut Said| said.end.is_none();
        let waited = self.shared.more.wait_timeout_while(said, time, runs);
        let (mut said, _) = waited.unwrap();
        match said.end {
            Some(_) => Self::ended(&mut said).map(Some),
            None => Ok(None),
        }
    }

    fn ended(said: &mut Said) -> crate::Result<Output> {
        match &said.end {
            Some(Ok(code)) => Ok(Output {
                code: *code,
                stdout: said.output.take(),
                stderr: said.errors.take(),
            }),
            Some(Err((kind, why))) => outside(|| Err(known(*kind, why))),
            None => Err(Error::other("it still runs")),
        }
    }
}

/// How a command ended, and what it said.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Its exit status; 128 and the number of the signal, if one ended it.
    pub code: i32,
    /// What it wrote to its output.
    pub stdout: Vec<u8>,
    /// What it wrote to its output for errors.
    pub stderr: Vec<u8>,
}

impl Output {
    /// An error with what it said, unless its exit status is 0.
    pub fn success(self) -> crate::Result<Self> {
        if self.code != 0 {
            let (code, errors) = (self.code, self.errors());
            return Err(Error::other(format!(
                "exit status {code}: {}",
                errors.trim()
            )));
        }
        Ok(self)
    }

    /// Its output as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into()
    }

    /// Its output for errors as text.
    pub fn errors(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into()
    }
}

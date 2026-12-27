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

use crate::boxes::session::{self, Event, Line};
use crate::boxes::{ALL_HOSTS, Open, Settings, control};
use std::io::{self, Cursor};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unkernel_rs::{MountSpec, PortForward, Vm, VmConfig};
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
    pub fn start(self) -> Result<Machine> {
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
                bail!(
                    "{} wants the network ({}), which was not allowed on this computer yet",
                    file.display(),
                    new.join(", ").escape_default()
                );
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
            inside: Some((Arc::new(vm), open)),
            ports,
        };
        // It is there when this is.
        control::connect(machine.vm()?)?.close();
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
    inside: Option<(Arc<Vm>, Option<Open>)>,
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

    fn vm(&self) -> Result<&Arc<Vm>> {
        match &self.inside {
            Some((vm, _)) => Ok(vm),
            None => bail!("the machine was stopped"),
        }
    }

    /// The port of this computer that leads to `port` in the machine.
    pub fn port(&self, port: u16) -> Result<u16> {
        let found = self.ports.iter().find(|(guest, _)| *guest == port);
        found
            .map(|(_, host)| *host)
            .ok_or_else(|| format_err!("port {port} of the machine is not published"))
    }

    /// Runs a command until it ends. The first part is the program.
    pub fn run<S: Into<String>>(&self, parts: impl IntoIterator<Item = S>) -> Result<Output> {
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
    pub fn wait_for_port(&self, port: u16, timeout: Duration) -> Result<()> {
        // Not one that listens for the machine itself only.
        let script = format!(
            "until cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | \
             grep -v -e ': 0100007F:' -e ': 0\\{{24\\}}01000000:' | \
             grep -q ':{port:04X} 0*:0000 0A '; do sleep 0.05; done"
        );
        let waited = self.command(["sh", "-c", &script]).timeout(timeout);
        match waited.wait()? {
            Some(output) => output.success().map(drop),
            None => bail!("nothing listens on port {port} of the machine after {timeout:?}"),
        }
    }

    /// Runs a command again and again until it succeeds.
    pub fn wait_for<S: Into<String>>(
        &self,
        parts: impl IntoIterator<Item = S>,
        timeout: Duration,
    ) -> Result<()> {
        let parts: Vec<String> = parts.into_iter().map(Into::into).collect();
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
                bail!(
                    "{} does not succeed after {timeout:?}{last}",
                    parts.join(" ")
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Stops it and all that runs in it. Then the file of its box is complete, and free.
    pub fn stop(mut self) -> Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> Result<()> {
        let Some((vm, open)) = self.inside.take() else {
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
        let _ = self.finish();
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
    pub fn output(self) -> Result<Output> {
        let (name, timeout) = (self.command.program.join(" "), self.timeout);
        self.wait()?.ok_or_else(|| {
            format_err!(
                "{name} did not end within {:?}",
                timeout.unwrap_or_default()
            )
        })
    }

    /// None if it took too long.
    fn wait(self) -> Result<Option<Output>> {
        let timeout = self.timeout;
        let process = self.spawn()?;
        let Some(timeout) = timeout else {
            return process.wait().map(Some);
        };
        match process.over.recv_timeout(timeout) {
            Ok(code) => process.ended(code).map(Some),
            Err(RecvTimeoutError::Timeout) => {
                process.kill();
                let _ = process.over.recv_timeout(Duration::from_secs(5));
                Ok(None)
            }
            Err(RecvTimeoutError::Disconnected) => bail!("the machine was stopped"),
        }
    }

    /// Starts it, and lets it run while the program goes on.
    pub fn spawn(self) -> Result<Process> {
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
        let line = Arc::new(Line::new(
            control::connect(machine.vm()?)?,
            Default::default(),
        ));
        let size = || (80, 24);
        session::start(&line, &command, size)?;
        let said = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let (signals, events) = channel();
        let (sender, over) = channel();
        {
            let said = said.clone();
            std::thread::spawn(move || {
                let mut output = |errors: bool, bytes: &[u8]| {
                    let said = &mut *said.lock().unwrap();
                    let to = if errors { &mut said.1 } else { &mut said.0 };
                    to.extend(bytes);
                    Ok(())
                };
                let input = Box::new(Cursor::new(input.unwrap_or_default()));
                let code = session::run(line, &command, input, &mut output, events, size);
                let _ = sender.send(code);
            });
        }
        Ok(Process {
            said,
            signals,
            over,
        })
    }
}

/// A command that runs in a [`Machine`]. It goes on if this is dropped, until the machine stops.
pub struct Process {
    /// Its output and that for errors.
    said: Arc<Mutex<(Vec<u8>, Vec<u8>)>>,
    signals: Sender<Event>,
    over: Receiver<Result<i32>>,
}

impl Process {
    /// What it has written to its output so far.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.said.lock().unwrap().0).into()
    }

    /// What it has written to its output for errors so far.
    pub fn errors(&self) -> String {
        String::from_utf8_lossy(&self.said.lock().unwrap().1).into()
    }

    /// Asks it to end (SIGTERM), and kills it if it does not within `grace`.
    pub fn stop(&self, grace: Duration) {
        let _ = self.signals.send(Event::Stop("TERM", grace));
    }

    /// Ends it at once.
    pub fn kill(&self) {
        let _ = self.signals.send(Event::Stop("KILL", Duration::ZERO));
    }

    /// Waits until it ends.
    pub fn wait(self) -> Result<Output> {
        match self.over.recv() {
            Ok(code) => self.ended(code),
            Err(_) => bail!("the machine was stopped"),
        }
    }

    fn ended(&self, code: Result<i32>) -> Result<Output> {
        let code = code?;
        let (stdout, stderr) = std::mem::take(&mut *self.said.lock().unwrap());
        Ok(Output {
            code,
            stdout,
            stderr,
        })
    }
}

/// How a command ended, and what it said.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Its exit status; 128 and the number of the signal, if one ended it.
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// An error with what it said, unless its exit status is 0.
    pub fn success(self) -> Result<Self> {
        if self.code != 0 {
            bail!("exit status {}: {}", self.code, self.errors().trim());
        }
        Ok(self)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into()
    }

    pub fn errors(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into()
    }
}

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
use crate::boxes::backup::copy_of;
use crate::boxes::paused::PauseInfo;
use crate::boxes::running::{no_names, pause, set_clock, sync};
use crate::boxes::session::{self, Event, Line, Rest};
use crate::boxes::{self, ALL_HOSTS, Open, Sent, Settings, Watch, control};
use crate::error::{ErrorKind, known, outside};
use crate::input::{Full, Input, Reader};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use unkernel_rs::{MountSpec, PortForward, RestoreOptions, Vm, VmConfig, VsockStream};
use wasmtime::{Result, bail, format_err};

/// How a [`Machine`] is to start.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct Start {
    file: Option<PathBuf>,
    temporary: bool,
    trust: bool,
    paused: IfPaused,
    memory: Option<u32>,
    cpus: Option<u32>,
    hosts: Vec<String>,
    /// The port of this computer, if it is to be a certain one, and that in the machine.
    ports: Vec<(Option<u16>, u16)>,
    mounts: Vec<MountSpec>,
}

/// What to do with a box that is paused.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum IfPaused {
    #[default]
    Refuse,
    Resume,
    Anew,
}

impl Start {
    /// Makes the box first, whose file must not be there yet. It can get as large as `size` bytes,
    /// of which its file has only what is used; the command `pocketbox` says 32 GiB.
    ///
    /// The memory, processors and hosts that were said before this are kept in the box, and the
    /// ports of [`publish_at`](Self::publish_at).
    pub fn create(self, size: u64) -> crate::Result<Self> {
        let Some(file) = &self.file else {
            return Err(Error::other("a plain machine has no file to make"));
        };
        let ports = self.ports.iter();
        let settings = Settings {
            mem: self.memory,
            cpus: self.cpus,
            allow_hosts: self.hosts.clone(),
            publish: ports
                .filter_map(|(from, port)| from.map(|from| format!("{from}:{port}")))
                .collect(),
            ..Settings::default()
        };
        boxes::create(file, size, &settings)?;
        Ok(self)
    }

    /// Lets a paused box go on where it was, with the memory, processors, hosts and ports it had.
    /// The folders it saw have to be there again. [`Machine::resumed`] has the commands that ran.
    ///
    /// Together with [`temporary`](Self::temporary) it stays paused, and many machines can go on
    /// from the same moment, with servers that are up already. They have the same random numbers
    /// in memory then, too.
    pub fn resume(mut self) -> Self {
        self.paused = IfPaused::Resume;
        self
    }

    /// Starts the box also if it is paused, and forgets what it was doing.
    pub fn anew(mut self) -> Self {
        self.paused = IfPaused::Anew;
        self
    }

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
        let mut paused = None;
        if let (Some(open), Some(file)) = (&open, &self.file) {
            settings.clone_from(&open.settings);
            paused = self.look_at(open.memory.info()?, file, &mut settings)?;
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
        let had_network = !settings.allow_hosts.is_empty() || !settings.publish.is_empty();
        if paused.is_some() && !had_network && !(self.hosts.is_empty() && self.ports.is_empty()) {
            bail!("it was paused without a network, and gets none while it goes on");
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
            let any = self.temporary || port.host_port == 0;
            ports.push((port, any));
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
            .map(|(port, any)| match (any, port.host_ip) {
                (true, _) => format!("0:{}", port.guest_port),
                (_, Ipv4Addr::LOCALHOST) => format!("{}:{}", port.host_port, port.guest_port),
                (_, ip) => format!("{ip}:{}:{}", port.host_port, port.guest_port),
            })
            .collect();
        let mut cfg = settings.vm_config()?;
        cfg.mounts = self.mounts;
        cfg.disks = open.as_ref().map(|open| open.disks.clone());
        let has_work = cfg.mounts.iter().any(|mount| mount.guest_path == "/work");
        let mut before = Vec::new();
        let (vm, ports) = if let (Some(open), Some(info)) = (&open, &paused) {
            let (rest, snapshot) = open.memory.read(&cfg)?;
            before = Ran::read(&rest, info)?;
            boot(cfg, ports, |cfg| {
                snapshot.restore_with_options(RestoreOptions::new().net(cfg.net))
            })?
        } else {
            let network = cfg.net.enabled;
            let (vm, ports) = boot(cfg, ports, Vm::boot)?;
            if !network {
                no_names(&vm)?;
            }
            (vm, ports)
        };
        let streams = vm.take_kept();
        if streams.len() != before.len() {
            bail!("its memory is damaged: some commands are not there");
        }
        let vm = Arc::new(vm);
        let machine = Machine {
            inside: Mutex::new(Some(Inside {
                vm: vm.clone(),
                open,
                // The program may go to another folder.
                file: std::path::absolute(self.file.unwrap_or_default()).unwrap_or_default(),
                temporary: self.temporary,
            })),
            stopping: Mutex::default(),
            ports,
            settings,
            has_work,
            starting: Arc::default(),
            running: Arc::default(),
            resumed: Mutex::default(),
        };
        for (stream, ran) in streams.into_iter().zip(before) {
            let line = Arc::new(Line::new(stream, control::another(&vm), ran.rest));
            let command = session::Command {
                program: ran.program,
                stdin: ran.open,
                ..session::Command::default()
            };
            session::go_on(&line, &command, SIZE);
            let process = machine.follow(line, command, Input::new(Vec::new(), ran.open));
            machine.resumed.lock().unwrap().push(process);
        }
        if paused.is_some() {
            set_clock(&vm)?;
        }
        // The machine has it alone, to end it.
        drop(vm);
        if let Some(Inside { open, .. }) = &*machine.inside.lock().unwrap()
            && let Some(open) = open.as_ref().filter(|_| !self.temporary)
        {
            // It runs: nobody can want to go back to then.
            open.memory.free()?;
        }
        // It is there when this is.
        machine.connect()?.stream.close();
        Ok(machine)
    }

    /// The box was paused, if there is `info`. With this it goes on, if it is to.
    fn look_at(
        &self,
        info: Option<PauseInfo>,
        file: &Path,
        settings: &mut Settings,
    ) -> Result<Option<PauseInfo>> {
        let name = file.display();
        let info = match (self.paused, info) {
            (IfPaused::Resume, Some(info)) => info,
            (IfPaused::Resume, None) => bail!("{name} is not paused"),
            (IfPaused::Refuse, Some(_)) => {
                let why = format!("{name} is paused: say whether to resume it or to start it anew");
                return Err(known(ErrorKind::Paused, why));
            }
            (_, None) | (IfPaused::Anew, _) => return Ok(None),
        };
        info.check()
            .map_err(|e| format_err!("{name}: {e}; it can only be started anew"))?;
        if info.terminal {
            bail!("{name} was paused with a program for a terminal, which it needs to go on");
        }
        let had = Settings {
            mem: info.mem,
            cpus: info.cpus,
            ..Settings::default()
        };
        let had = had.vm_config()?;
        if self.memory.is_some_and(|mib| mib != had.memory_mib)
            || self.cpus.is_some_and(|count| count != had.cpus)
        {
            bail!("{name} was paused, and goes on with the memory and processors it had");
        }
        settings.mem = info.mem;
        settings.cpus = info.cpus;
        settings.allow_hosts.clone_from(&info.allow_hosts);
        settings.publish.clone_from(&info.publish);
        Ok(Some(info))
    }
}

/// A command that ran when the box was paused.
#[derive(Serialize, Deserialize)]
struct Ran {
    program: Vec<String>,
    rest: Rest,
    /// Whether its input goes on.
    #[serde(default)]
    open: bool,
}

impl Ran {
    /// What is in the file with the memory.
    fn read(bytes: &[u8], info: &PauseInfo) -> Result<Vec<Self>> {
        if info.machine {
            return Ok(serde_json::from_slice(bytes)?);
        }
        Ok(vec![Self {
            program: info.command.clone(),
            rest: serde_json::from_slice(bytes)?,
            open: false,
        }])
    }
}

/// There is no terminal, so nobody asks for more than some size.
const SIZE: fn() -> (u16, u16) = || (80, 24);

/// With a free port for those that are to get one.
fn boot(
    mut cfg: VmConfig,
    mut ports: Vec<(PortForward, bool)>,
    how: impl Fn(VmConfig) -> Result<Vm>,
) -> Result<(Vm, Vec<(u16, u16)>)> {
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
        match how(cfg.clone()) {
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
    inside: Mutex<Option<Inside>>,
    /// Held by who stops it, and why that went wrong.
    stopping: Mutex<Option<(ErrorKind, String)>>,
    /// In the machine, and on this computer.
    ports: Vec<(u16, u16)>,
    /// With which it started, for when it is paused.
    settings: Settings,
    has_work: bool,
    /// Held by whoever starts a command or writes to one, and alone by who pauses.
    starting: Arc<RwLock<()>>,
    running: Arc<Commands>,
    resumed: Mutex<Vec<Process>>,
}

/// The commands that run, in the order they were started.
type Commands = Mutex<Vec<Runs>>;

#[derive(Clone)]
struct Runs {
    line: Arc<Line<VsockStream>>,
    program: Vec<String>,
    input: Arc<Input>,
}

struct Inside {
    vm: Arc<Vm>,
    open: Option<Open>,
    file: PathBuf,
    temporary: bool,
}

impl Inside {
    /// The box, if what is done with it stays.
    fn kept(&self) -> Result<&Open> {
        match &self.open {
            Some(open) if !self.temporary => Ok(open),
            _ => bail!("what changes in this machine is not kept: it has no box, or is temporary"),
        }
    }

    /// Ends the machine. Then the file of the box is complete, and free.
    fn end(self) -> Result<()> {
        self.vm.shutdown();
        match self.open {
            Some(open) => {
                let closed = open.close();
                Arc::new(open).drop_with(self.vm);
                Ok(closed?)
            }
            None => Ok(()),
        }
    }
}

fn stopped() -> wasmtime::Error {
    known(ErrorKind::Stopped, "the machine was stopped")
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

    fn connect(&self) -> Result<Line<VsockStream>> {
        let vm = self.inside.lock().unwrap().as_ref().map(|i| i.vm.clone());
        let gone = || self.inside.lock().unwrap().is_none();
        let vm = vm.ok_or_else(stopped)?;
        let stream = control::connect_unless(&vm, gone)?;
        Ok(Line::new(stream, control::another(&vm), Rest::default()))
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
            open: false,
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

    /// Keeps what is on the disk of the box now as a snapshot in its file, while the machine goes
    /// on. [`Open::restore`](crate::boxes::Open::restore) makes a box that does not run what it
    /// was then.
    pub fn snapshot(&self, name: &str) -> crate::Result<()> {
        outside(|| self.while_still(|inside| Ok(inside.kept()?.snapshot(name)?)))
    }

    /// Puts a copy of the box as it is now under `place`, as [`boxes::backup`] does, while the
    /// machine goes on. It has the disk, and not the memory.
    pub fn backup(&self, place: &str, keep: Option<usize>, watch: &Watch) -> crate::Result<Sent> {
        outside(|| {
            let (_dir, copy) = self.while_still(|inside| {
                let open = inside.kept()?;
                let file = &inside.file;
                // On the same disk many systems need no time and room for it.
                let dir = tempfile::tempdir_in(file.parent().unwrap_or(file))?;
                let copy = copy_of(file, open, dir.path())?;
                Ok((dir, copy))
            })?;
            Ok(boxes::backup(&copy, place, keep, watch)?)
        })
    }

    /// Does `work` while nothing changes on the disk, on which is all that was written.
    fn while_still<T>(&self, work: impl FnOnce(&Inside) -> Result<T>) -> Result<T> {
        let inside = self.inside.lock().unwrap();
        let inside = inside.as_ref().ok_or_else(stopped)?;
        inside.kept()?;
        sync(&inside.vm)?;
        let _still = inside.vm.freeze()?;
        work(inside)
    }

    /// Keeps the box as it is now, with its memory and all that runs in it, in its file, and ends
    /// the machine. With [`Start::resume`] it goes on, also on another computer. If this fails,
    /// the machine goes on.
    ///
    /// Whoever waits for a command in it is told that it was paused. What nobody read of its
    /// output until then stays with its [`Process`]. One whose input is [open](Command::open_input)
    /// can be written to again when it goes on.
    pub fn pause(&self) -> crate::Result<()> {
        outside(|| {
            let _alone = self.starting.write().unwrap();
            let mut there = self.inside.lock().unwrap();
            let inside = there.as_ref().ok_or_else(stopped)?;
            let settings = &self.settings;
            let info = PauseInfo::of_machine(settings, self.has_work);
            // Those of the last look, for what is written about them.
            let looked = Mutex::new(Vec::new());
            let lines = || {
                let running = self.running.lock().unwrap();
                let all = running.iter().filter(|one| one.line.is_running());
                let all: Vec<Runs> = all.cloned().collect();
                let lines = all.iter().map(|one| one.line.clone()).collect();
                *looked.lock().unwrap() = all;
                lines
            };
            let what = |rest: &[Rest]| {
                let all = looked.lock().unwrap();
                let all = all.iter().zip(rest).map(|(one, rest)| {
                    let open = !rest.stdin_over;
                    // What did not arrive yet is in this process.
                    if open && !one.input.is_idle() {
                        bail!("a command has not taken all of its input yet");
                    }
                    Ok(Ran {
                        program: one.program.clone(),
                        rest: rest.clone(),
                        open,
                    })
                });
                Ok(serde_json::to_vec(&all.collect::<Result<Vec<_>>>()?)?)
            };
            pause(&inside.vm, inside.kept()?, info, settings, lines, what)?;
            // Who writes now is not told that it went on with the box.
            looked
                .lock()
                .unwrap()
                .iter()
                .for_each(|one| one.input.end());
            there.take().map_or(Ok(()), Inside::end)
        })
    }

    /// The commands that ran in the box when it was paused, in the order they were started, if
    /// it was [`resumed`](Start::resume). They are given once, and go on without that too. What they
    /// say is kept until then.
    pub fn resumed(&self) -> Vec<Process> {
        std::mem::take(&mut *self.resumed.lock().unwrap())
    }

    /// As [`resumed`](Self::resumed), one at a time.
    pub fn next_resumed(&self) -> Option<Process> {
        let mut resumed = self.resumed.lock().unwrap();
        (!resumed.is_empty()).then(|| resumed.remove(0))
    }

    /// Stops it and all that runs in it, also for other threads that wait for that. Then the file
    /// of its box is complete, and free.
    pub fn stop(&self) -> crate::Result<()> {
        // Whoever comes second waits for the first, and is told the same.
        let mut wrong = self.stopping.lock().unwrap();
        let inside = self.inside.lock().unwrap().take();
        if let Some(inside) = inside {
            let ended = outside(|| inside.end());
            *wrong = ended.err().map(|e| (e.kind(), format!("{e:#}")));
        }
        match &*wrong {
            Some((kind, why)) => outside(|| Err(known(*kind, why))),
            None => Ok(()),
        }
    }

    /// Lets a command go on that was started, and keeps what it says.
    fn follow(
        &self,
        line: Arc<Line<VsockStream>>,
        command: session::Command,
        input: Arc<Input>,
    ) -> Process {
        let program = command.program.clone();
        line.set_running();
        let running = self.running.clone();
        running.lock().unwrap().push(Runs {
            line: line.clone(),
            program: program.clone(),
            input: input.clone(),
        });
        let shared = Arc::new(Shared::default());
        let (signals, events) = channel();
        {
            let (shared, input) = (shared.clone(), input.clone());
            std::thread::spawn(move || {
                let mut output = |errors: bool, bytes: &[u8]| {
                    shared.add(errors, bytes);
                    Ok(())
                };
                let from = Box::new(Reader(input.clone()));
                let to = line.clone();
                let run = || session::run(to, &command, from, &mut output, events, SIZE);
                // Whoever waits is always told.
                let end = catch_unwind(AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err(format_err!("the connection to it broke")));
                let mut all = running.lock().unwrap();
                all.retain(|other| !Arc::ptr_eq(&other.line, &line));
                drop((all, line));
                let end = outside(|| end).map_err(|e| (e.kind(), format!("{e:#}")));
                // Once wait returns, no writer can add to the input.
                input.end();
                shared.said.lock().unwrap().end = Some(end);
                shared.more.notify_all();
            });
        }
        Process {
            shared,
            signals,
            program,
            input,
            starting: self.starting.clone(),
        }
    }
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("ports", &self.ports)
            .finish_non_exhaustive()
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
    open: bool,
    timeout: Option<Duration>,
}

// Without its variables and input, which may be secret.
impl std::fmt::Debug for Command<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command")
            .field("program", &self.command.program)
            .field("user", &self.command.user)
            .field("folder", &self.command.cwd)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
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

    /// Lets a command that is [started](Self::spawn) have more input while it runs, with
    /// [`Process::write`]. It comes after that of [`input`](Self::input), if there is some, and ends
    /// with [`Process::close_input`].
    pub fn open_input(mut self) -> Self {
        self.open = true;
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
        // Nobody could write to it.
        process.close_input();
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
            open,
            ..
        } = self;
        if command.program.is_empty() {
            bail!("there is no command to run");
        }
        command.stdin = open || input.is_some();
        let settings = &machine.settings;
        command.or(&settings.env, &settings.user, &settings.workdir);
        let _starting = machine.starting.read().unwrap();
        let line = Arc::new(machine.connect()?);
        session::start(&line, &command, SIZE)?;
        let input = Input::new(input.unwrap_or_default(), open);
        Ok(machine.follow(line, command, input))
    }
}

/// A command that runs in a [`Machine`]. What it says is kept here until it is read. It goes on if
/// this is dropped, until the machine stops, with the end of its input, and what it says then is
/// lost.
pub struct Process {
    shared: Arc<Shared>,
    signals: Sender<Event>,
    program: Vec<String>,
    input: Arc<Input>,
    /// That of the machine.
    starting: Arc<RwLock<()>>,
}

/// What a command says, and who waits for more.
#[derive(Default)]
struct Shared {
    said: Mutex<Said>,
    more: Condvar,
}

impl Shared {
    fn add(&self, errors: bool, bytes: &[u8]) {
        let said = &mut *self.said.lock().unwrap();
        if said.unwanted {
            return;
        }
        let to = if errors {
            &mut said.errors
        } else {
            &mut said.output
        };
        to.bytes.extend(bytes);
        self.more.notify_all();
    }
}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Process")
            .field("command", &self.program)
            .finish_non_exhaustive()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.close_input();
        // The command may go on for long.
        let said = &mut *self.shared.said.lock().unwrap();
        said.unwanted = true;
        said.output.take();
        said.errors.take();
    }
}

#[derive(Default)]
struct Said {
    /// Nobody can read it any more.
    unwanted: bool,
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
    /// The program and what it got.
    pub fn command(&self) -> &[String] {
        &self.program
    }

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

    /// Gives it more to read from its standard input, if that is [open](Command::open_input).
    /// Waits while the command does not take what is there already. That this returns does not
    /// mean that the command has read it.
    pub fn write(&self, mut bytes: &[u8]) -> crate::Result<()> {
        while !bytes.is_empty() {
            self.input.wait_for_room();
            let written = {
                // All of it goes on with the box, or comes too late.
                let _starting = self.starting.read().unwrap();
                self.input.write(bytes)
            };
            match written {
                Ok(count) => bytes = &bytes[count..],
                Err(Full::Closed) => {
                    return Err(Error::other("the input of the command is not open"));
                }
                Err(Full::Over) => {
                    let said = self.shared.said.lock().unwrap();
                    let runs = |said: &mut Said| said.end.is_none();
                    let said = self.shared.more.wait_while(said, runs).unwrap();
                    return match &said.end {
                        Some(Err((kind, why))) => outside(|| Err(known(*kind, why))),
                        _ => Err(Error::other("the command has ended")),
                    };
                }
            }
        }
        Ok(())
    }

    /// Ends its input: the command reads the end of it after what was written. Without
    /// [`open_input`](Command::open_input) that was so from the start.
    pub fn close_input(&self) {
        self.input.close();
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
#[non_exhaustive]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_can_share_machines_and_processes() {
        fn all<T: Send + Sync + std::fmt::Debug>() {}
        all::<Start>();
        all::<Machine>();
        all::<Process>();
        all::<Output>();
        all::<Error>();
    }

    #[test]
    fn nothing_is_kept_of_what_nobody_can_read() {
        let shared = Arc::new(Shared::default());
        let process = Process {
            shared: shared.clone(),
            signals: channel().0,
            program: Vec::new(),
            input: Input::new(Vec::new(), true),
            starting: Arc::default(),
        };
        shared.add(false, b"out");
        shared.add(true, b"err");
        assert_eq!(
            (process.text(), process.errors()),
            ("out".into(), "err".into())
        );
        drop(process);
        shared.add(false, b"more");
        let said = shared.said.lock().unwrap();
        assert_eq!(
            said.output.bytes.capacity() + said.errors.bytes.capacity(),
            0
        );
    }
}

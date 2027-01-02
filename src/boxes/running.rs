//! A box that runs in this process, from its start until its file is free again, and its commands,
//! with a terminal or without. Another process can start more of them, and stop or pause it.
//!
//! This is what the command `pocketbox` needs, and changes with it. [`Machine`](crate::Machine) is
//! the one for programs.

pub use super::session::{Command, Event, GRACE, Output, code_of};

use super::session::{self, Line, Rest};
use super::{Open, RunInfo, Settings, control, paused};
use crate::error::outside;
use pocketbox_host::System;
use std::io::Read;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use unkernel_rs::{ExecOptions, MountSpec, RestoreOptions, Vm, VsockStream};
use wasmtime::{Result, bail};

/// The size of the terminal, in columns and rows.
pub type Size = fn() -> (u16, u16);

/// How a box starts this time.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Instead of those in its file.
    pub settings: Settings,
    /// The folder it sees at /work.
    pub work: Option<PathBuf>,
    /// Whether it cannot change that.
    pub read_only: bool,
    /// Whether it goes on where it was paused, with the command and settings it had then.
    pub resume: bool,
}

/// A box that runs. It ends when this is dropped, or better with [`end`](Self::end).
pub struct Running {
    inside: Option<Inside>,
    host: Arc<control::Host>,
    command: Command,
    resumed: bool,
    events: Option<Receiver<Event>>,
    /// Where events for the command go, while there is one.
    to_command: Arc<Mutex<Option<Sender<Event>>>>,
}

struct Inside {
    vm: Arc<Vm>,
    line: Arc<Line<VsockStream>>,
    open: Arc<Open>,
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("command", &self.command.program)
            .field("paused", &self.is_paused())
            .finish_non_exhaustive()
    }
}

impl Running {
    /// Starts the box at `path`, which is `open`, for `command`. What comes from `events` is for
    /// it, and others who get at the box use `sender`.
    pub fn start(
        path: &Path,
        open: Open,
        plan: Plan,
        command: Command,
        events: (Sender<Event>, Receiver<Event>),
    ) -> crate::Result<Self> {
        outside(|| Self::start_it(path, open, plan, command, events))
    }

    fn start_it(
        path: &Path,
        open: Open,
        plan: Plan,
        mut command: Command,
        (sender, events): (Sender<Event>, Receiver<Event>),
    ) -> Result<Self> {
        crate::prepare();
        let Plan {
            settings,
            work,
            read_only,
            resume,
        } = plan;
        command.or(&settings.env, &settings.user, &settings.workdir);
        let mut cfg = settings.vm_config()?;
        cfg.disks = Some(open.disks.clone());
        if let Some(dir) = &work {
            command.cwd = Some("/work".into());
            cfg.mounts.push(MountSpec {
                host_path: dir.clone(),
                guest_path: "/work".into(),
                read_only,
                copy_on_write: false,
            });
        }
        let (vm, line) = if resume {
            let (rest, snapshot) = open.memory.read(&cfg)?;
            let vm = snapshot.restore_with_options(RestoreOptions::new())?;
            let Some(stream) = vm.take_kept().pop() else {
                bail!("its memory is damaged: there is no command");
            };
            set_clock(&vm)?;
            let vm = Arc::new(vm);
            let line = Line::new(
                stream,
                control::another(&vm),
                serde_json::from_slice(&rest)?,
            );
            (vm, line)
        } else {
            let network = cfg.net.enabled;
            let vm = Arc::new(Vm::boot(cfg)?);
            if !network {
                no_names(&vm)?;
            }
            let stream = control::connect(&vm)?;
            let line = Line::new(stream, control::another(&vm), Rest::default());
            (vm, line)
        };
        let (line, open) = (Arc::new(line), Arc::new(open));
        let since = now();
        let info = RunInfo {
            pid: std::process::id(),
            since,
            command: command.program.clone(),
            work: work.clone(),
            allow_hosts: settings.allow_hosts.clone(),
            publish: settings.publish.clone(),
            env: settings.env.clone(),
            user: settings.user.clone(),
            workdir: settings.workdir.clone(),
        };
        let pause = {
            let info = paused::PauseInfo {
                version: paused::PauseInfo::version(),
                kernel: paused::PauseInfo::kernel(),
                engine: pocketbox_cpu::enabled(),
                since,
                command: command.program.clone(),
                terminal: command.terminal,
                machine: false,
                work: work.is_some(),
                mem: settings.mem,
                cpus: settings.cpus,
                allow_hosts: settings.allow_hosts.clone(),
                publish: settings.publish.clone(),
            };
            let (vm, line, open, one) = (vm.clone(), line.clone(), open.clone(), Mutex::new(()));
            move || {
                let _one = one.lock().unwrap();
                let end = Instant::now() + Duration::from_secs(5);
                while !line.is_running() {
                    if Instant::now() > end {
                        bail!("it has no command that could go on");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let lines = || vec![line.clone()];
                let what = |rest: &[Rest]| Ok(serde_json::to_vec(&rest[0])?);
                pause(&vm, &open, info.clone(), &settings, lines, what)
            }
        };
        let host = control::Host::new(path, vm.clone(), info, sender, Arc::new(pause))?;
        let host = Arc::new(host);
        let (to_command, command_events) = channel();
        let to_command = Arc::new(Mutex::new(Some(to_command)));
        {
            let (host, to_command) = (host.clone(), to_command.clone());
            std::thread::spawn(move || {
                for event in events {
                    let to_command = to_command.lock().unwrap().clone();
                    // Ctrl+C is for our command, while there is one.
                    if let Event::Stop(signal, grace) = &event
                        && (*signal != "INT" || to_command.is_none())
                    {
                        host.stop(*grace);
                    }
                    if let Some(to_command) = to_command {
                        let _ = to_command.send(event);
                    }
                }
            });
        }
        Ok(Self {
            inside: Some(Inside { vm, line, open }),
            host,
            command,
            resumed: resume,
            events: Some(command_events),
            to_command,
        })
    }

    /// Runs the command, or lets it go on, and says with what it ended. Once only.
    pub fn run(
        &mut self,
        input: Box<dyn Read + Send>,
        output: &mut Output,
        size: Size,
    ) -> crate::Result<i32> {
        outside(|| self.run_it(input, output, size))
    }

    fn run_it(
        &mut self,
        input: Box<dyn Read + Send>,
        output: &mut Output,
        size: Size,
    ) -> Result<i32> {
        let (Some(Inside { line, open, .. }), Some(events)) = (&self.inside, self.events.take())
        else {
            bail!("its command ran already");
        };
        let result = (|| {
            if self.resumed {
                session::go_on(line, &self.command, size);
            } else {
                session::start(line, &self.command, size)?;
            }
            // It runs: nobody can want to go back to then.
            open.memory.free()?;
            session::run(line.clone(), &self.command, input, output, events, size)
        })();
        self.to_command.lock().unwrap().take();
        result
    }

    /// Whether the command did not end, but was paused with the box.
    pub fn is_paused(&self) -> bool {
        self.inside.as_ref().is_some_and(|i| i.line.has_left())
    }

    /// Ends the box, after the commands of others in it; if there are some, it calls `waits`
    /// before. Then its file is free for the next one.
    pub fn end(mut self, waits: impl FnOnce()) -> crate::Result<()> {
        outside(|| self.finish(waits))
    }

    fn finish(&mut self, waits: impl FnOnce()) -> Result<()> {
        let paused = self.is_paused();
        let Some(Inside { vm, line, open }) = self.inside.take() else {
            return Ok(());
        };
        self.to_command.lock().unwrap().take();
        if !paused {
            self.host.close(waits);
        }
        vm.shutdown();
        let closed = open.close();
        self.host.leave();
        open.drop_with((vm, line));
        self.host.forget();
        Ok(closed?)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.finish(|| {});
    }
}

/// A connection with a box that runs, maybe in another process, for one more command in it.
pub struct Attached {
    path: PathBuf,
    stream: TcpStream,
    info: RunInfo,
}

impl std::fmt::Debug for Attached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attached")
            .field("path", &self.path)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Attached {
    /// None if the box at `path` does not run, or belongs to another user.
    pub fn new(path: &Path) -> crate::Result<Option<Self>> {
        let found = outside(|| control::session(&System, path))?;
        let path = path.to_path_buf();
        Ok(found.map(|(stream, info)| Self { path, stream, info }))
    }

    /// What there is to know about that box.
    pub fn info(&self) -> &RunInfo {
        &self.info
    }

    /// Runs the command, and says with what it ended.
    pub fn run(
        self,
        command: &Command,
        input: Box<dyn Read + Send>,
        output: &mut Output,
        events: Receiver<Event>,
        size: Size,
    ) -> crate::Result<i32> {
        outside(|| {
            let path = self.path;
            let another = move || match control::session(&System, &path)? {
                Some((stream, _)) => Ok(stream),
                None => bail!("the box does not run"),
            };
            let line = Line::new(self.stream, Box::new(another), Rest::default());
            let line = Arc::new(line);
            let mut command = command.clone();
            command.or(&self.info.env, &self.info.user, &self.info.workdir);
            session::start(&line, &command, size)?;
            session::run(line, &command, input, output, events, size)
        })
    }
}

/// What the guest has written so far is on its disk then.
pub(crate) fn sync(vm: &Vm) -> Result<()> {
    if as_root(vm, "sync", &[])? != Some(0) {
        bail!("the guest could not write all to its disk");
    }
    Ok(())
}

/// The guest's clock stood still while it was paused.
pub(crate) fn set_clock(vm: &Vm) -> Result<()> {
    as_root(vm, "date", &["-s", &format!("@{}", now())])?;
    Ok(())
}

/// For a guest without a network, run by root. Nobody answers there what the address of a name is,
/// and programs would wait for that. With a network the guest writes the file itself, which then
/// stays in the box. What a user wrote there stays, too, and so does what is not in the box: /etc may
/// be a folder of the host. A file that is one cannot be removed, and is not written to then.
#[doc(hidden)]
pub const NO_NAMES: &str = "f=/etc/resolv.conf; \
    on=$(stat -Lc %d /etc) && [ \"$on\" = \"$(stat -Lc %d /)\" ] || exit 0; \
    if [ ! -e $f ] || [ \"$(cat $f)\" = 'nameserver 10.0.2.3' ]; then \
    rm -f $f && echo 'options timeout:0 attempts:1' > $f; fi";

pub(crate) fn no_names(vm: &Vm) -> Result<()> {
    as_root(vm, "sh", &["-c", NO_NAMES])?;
    Ok(())
}

fn as_root(vm: &Vm, program: &str, args: &[&str]) -> Result<Option<i32>> {
    let mut options = ExecOptions::new(program, args.iter().copied());
    options.user = Some("root".into());
    Ok(vm.exec(&options)?.exit_code)
}

/// Keeps the box as it is now in its file, with the connections `lines` and `what` it is to be
/// told of them, and ends the VM. If that fails, the box goes on.
pub(crate) fn pause(
    vm: &Vm,
    open: &Open,
    mut info: paused::PauseInfo,
    settings: &Settings,
    lines: impl Fn() -> Vec<Arc<Line<VsockStream>>>,
    what: impl Fn(&[Rest]) -> Result<Vec<u8>>,
) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(5);
    // If it never goes on, this is what is left.
    sync(vm)?;
    // It may go on with what it was given for one run.
    open.trust(settings)?;
    loop {
        let mut frozen = vm.freeze()?;
        let lines = lines();
        let release = || lines.iter().for_each(|line| line.release());
        let kept = (|| {
            let rest = lines.iter().map(|line| line.hold());
            let rest = what(&rest.collect::<Result<Vec<_>>>()?)?;
            let streams: Vec<_> = lines.iter().map(|line| &line.stream).collect();
            frozen.keep(&streams)?;
            Ok(rest)
        })();
        let rest = match kept {
            Ok(rest) => rest,
            Err(e) => {
                release();
                drop(frozen);
                // A moment later it may be done with what it is at.
                if Instant::now() > end {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        info.since = now();
        let written = open.memory.write(&info, &rest, &frozen.snapshot);
        if written.is_ok() {
            lines.iter().for_each(|line| line.leave());
            frozen.stop();
        } else {
            release();
        }
        return written;
    }
}

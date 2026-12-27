//! `pocketbox open` and `resume`: a box with our terminal.

use crate::args::BoxArgs;
use crate::terminal::{RawModeGuard, events, terminal_size};
use pocketbox::ErrorKind;
use pocketbox::boxes::running::{Attached, Command, Plan, Running};
use pocketbox::boxes::{Open, Settings};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wasmtime::{Result, bail, format_err};

/// The variables for the guest: NAME=VALUE, or NAME for the one we have, which others cannot see
/// in the list of processes.
pub fn guest_env(list: &[String], file: Option<&Path>) -> Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    if let Some(file) = file {
        let text =
            std::fs::read_to_string(file).map_err(|e| format_err!("{}: {e}", file.display()))?;
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((name, value)) = line.split_once('=').filter(|(name, _)| !name.is_empty())
            else {
                // Not what is in it: it may be a secret.
                bail!("{}: line {} is not NAME=VALUE", file.display(), i + 1);
            };
            env.push((name.into(), value.into()));
        }
    }
    for text in list {
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, value.to_string()),
            None => match std::env::var(text) {
                Ok(value) => (&text[..], value),
                Err(_) => bail!("there is no variable {text} to give to the box"),
            },
        };
        if name.is_empty() {
            bail!("--env needs NAME=VALUE");
        }
        env.push((name.into(), value));
    }
    Ok(env)
}

/// What counts when a box starts, and not for one that runs.
pub struct Start {
    pub start: BoxArgs,
    pub work: Option<PathBuf>,
    pub read_only: bool,
    pub no_work: bool,
    pub trust: bool,
    pub anew: bool,
}

/// Output of the command, to ours.
fn pass_on(stderr: bool, bytes: &[u8]) -> io::Result<()> {
    if stderr {
        return io::stderr().lock().write_all(bytes);
    }
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

/// Asks before a box that was not made on this computer gets to the network.
pub fn ask_for_network(open: &Open, path: &Path, settings: &Settings) -> Result<()> {
    let new = open.not_allowed(settings)?;
    if new.is_empty() {
        return Ok(());
    }
    // Not as it is: it could move the cursor and hide something.
    let list: Vec<_> = new.iter().map(|h| h.escape_default().to_string()).collect();
    let (name, list) = (path.display(), list.join(", "));
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        bail!(
            "{name} wants the network ({list}), which was not allowed on this computer yet: \
             start it once in a terminal, or with `pocketbox open --trust {name} …`"
        );
    }
    eprint!("{name} wants the network: {list}. Allow that on this computer? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!(
            "not allowed; `pocketbox set {name} --no-hosts --no-ports` makes it a box without network"
        );
    }
    Ok(open.trust(settings)?)
}

/// The folder a box sees when none is named: the current one, unless that is far more than a
/// project.
fn work_folder() -> Result<Option<PathBuf>> {
    let dir = std::env::current_dir()?;
    let real = dir.canonicalize()?;
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .and_then(|home| Path::new(&home).canonicalize().ok());
    let too_much = real.parent().is_none() || home.is_some_and(|home| home.starts_with(&real));
    Ok((!too_much).then_some(dir))
}

pub fn cmd_open(file: &Path, start: Start, mut command: Command) -> Result<i32> {
    let check_terminal = |command: &Command| {
        if command.program.is_empty() && !command.terminal {
            bail!("a shell needs a terminal; give a command to run");
        }
        Ok(())
    };
    // What happens until the command is there is not forgotten.
    let (sender, events) = events(terminal_size);
    let end = Instant::now() + Duration::from_secs(3);
    let open = loop {
        match Open::new(file) {
            Ok(open) => break open,
            Err(e) if e.kind() == ErrorKind::Busy => {
                if let Some(running) = Attached::new(file)? {
                    if start.start.is_some()
                        || start.work.is_some()
                        || start.read_only
                        || start.anew
                    {
                        bail!(
                            "{} is running already, and what it may use is said when it starts: \
                             stop it first",
                            file.display()
                        );
                    }
                    let work = running.info().work.clone();
                    if let Some(work) = work.filter(|_| !start.no_work) {
                        if std::env::current_dir().ok().as_ref() != Some(&work) {
                            eprintln!("It is running already, with {} at /work.", work.display());
                        }
                        command.cwd = Some("/work".into());
                    }
                    check_terminal(&command)?;
                    let _raw = command.terminal.then(RawModeGuard::enter);
                    let input = Box::new(io::stdin());
                    let code = running.run(&command, input, &mut pass_on, events, terminal_size)?;
                    return Ok(code);
                }
                // It may be about to start, or to end.
                if Instant::now() > end {
                    return Err(e.into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    };
    let paused = open.paused()?;
    let paused = if start.anew { None } else { paused };
    if let Some(info) = &paused {
        if info.machine {
            let file = file.display();
            bail!(
                "{file} was paused by a program that has it as a library, which can let it go on; \
                 `pocketbox open --anew {file}` starts it without what it was doing"
            );
        }
        info.check().map_err(|e| {
            let file = file.display();
            format_err!(
                "{file}: {e}; `pocketbox open --anew {file}` starts it without what it was doing"
            )
        })?;
        if !command.program.is_empty() || start.start.is_some() {
            bail!(
                "{0} is paused: `pocketbox resume {0}` lets it go on as it was, and \
                 `pocketbox open --anew {0}` starts it without what it was doing",
                file.display()
            );
        }
        if info.terminal && !command.terminal {
            bail!("it was paused with a program for a terminal, which it needs to go on");
        }
        command.program.clone_from(&info.command);
        command.terminal = info.terminal;
    } else {
        check_terminal(&command)?;
    }
    let had_work = paused.as_ref().map(|info| info.work);
    let work = match start.work {
        _ if start.no_work && had_work == Some(true) => {
            bail!("it was paused with a folder at /work, which it needs to go on")
        }
        _ if start.no_work => None,
        Some(dir) => Some(std::path::absolute(dir)?),
        None if had_work == Some(false) => None,
        None => {
            let dir = work_folder()?;
            if dir.is_none() && had_work.is_some() {
                bail!("it was paused with a folder at /work: `--work DIR` says which one it gets");
            }
            if dir.is_none() {
                eprintln!(
                    "This folder has more than a project in it, so the box does not see it. \
                     `--work DIR` gives it one."
                );
            }
            dir
        }
    };
    let mut settings = start.start.on(open.settings.clone());
    if let Some(info) = &paused {
        settings.mem = info.mem;
        settings.cpus = info.cpus;
        settings.allow_hosts.clone_from(&info.allow_hosts);
        settings.publish.clone_from(&info.publish);
    }
    // What is said now for one run is allowed by that.
    let wanted = if paused.is_some() {
        &settings
    } else {
        &open.settings
    };
    if start.trust {
        open.trust(wanted)?;
    }
    ask_for_network(&open, file, wanted)?;
    let plan = Plan {
        settings,
        work,
        read_only: start.read_only,
        resume: paused.is_some(),
    };
    let terminal = command.terminal;
    let mut running = Running::start(file, open, plan, command, (sender, events))?;
    let result = {
        let _raw = terminal.then(RawModeGuard::enter);
        running.run(Box::new(io::stdin()), &mut pass_on, terminal_size)
    };
    let paused = running.is_paused();
    if paused {
        // A program for a terminal leaves the cursor anywhere.
        let line = if terminal { "\n" } else { "" };
        eprintln!(
            "{line}Paused; `pocketbox resume {}` lets it go on.",
            file.display()
        );
    }
    running.end(|| eprintln!("The box runs until the other commands in it have ended."))?;
    if paused { Ok(PAUSED) } else { Ok(result?) }
}

/// The exit status of a run that was paused: as if a signal had stopped it (SIGSTOP).
const PAUSED: i32 = 128 + 19;

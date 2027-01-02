//! The command `pocketbox`: what the library does, with a terminal.

#[macro_use]
mod print;

mod args;
mod audit;
mod bench;
mod boxes;
mod exec;
mod guest;
mod lab;
mod licenses;
mod lines;
mod lock;
mod open;
mod pack;
mod private;
mod replay;
mod serve;
mod terminal;
mod vm;

use args::{BoxArgs, Cli, Commands};
use clap::Parser;
use open::{Start, cmd_open, guest_env};
use pocketbox::boxes::running;
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use wasmtime::{Result, bail};

/// Whether the exit status is that of a command in the guest, so that our own errors need others.
static RUNS_COMMAND: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            let text = format!("{e:#}");
            eprintln!("pocketbox error: {text}");
            ExitCode::from(if RUNS_COMMAND.load(Ordering::Relaxed) {
                running::code_of(&text)
            } else {
                1
            })
        }
    }
}

fn run() -> Result<i32> {
    pocketbox::prepare();
    pocketbox::on_kernel_compile(|why| {
        eprintln!("pocketbox: compiling the Linux kernel, which can take a minute: {why}");
    });
    let mut args = pack::install(std::env::args_os().collect())?;
    let runs = |args: &[OsString]| {
        let runs = |arg: &OsString| ["open", "resume", "exec", "shell"].iter().any(|c| arg == c);
        RUNS_COMMAND.store(args.get(1).is_some_and(runs), Ordering::Relaxed);
    };
    runs(&args);
    // `pocketbox tools.qcow2` starts it.
    if let Some(file) = args.get(1).map(PathBuf::from) {
        let named = file.extension().is_some_and(|e| e == "qcow2");
        if named && !file.exists() {
            RUNS_COMMAND.store(true, Ordering::Relaxed);
            let name = file.display();
            bail!("{name} is not there; `pocketbox new {name}` makes it");
        }
        // One in use cannot even be read on Windows: `open` has the message for that.
        if named || pocketbox::boxes::is_one(&file) {
            args.insert(1, "open".into());
            runs(&args);
        }
    }
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() && RUNS_COMMAND.load(Ordering::Relaxed) => {
            e.print()?;
            return Ok(125);
        }
        Err(e) => e.exit(),
    };
    match cli.command {
        Commands::New { file, start, size } => boxes::new(&file, start, size),
        Commands::Open {
            file,
            start,
            user,
            work,
            read_only,
            no_work,
            trust,
            anew,
            env,
            env_file,
            stdin,
            cmd,
        } => cmd_open(
            &file,
            Start {
                start,
                work,
                read_only,
                no_work,
                trust,
                anew,
            },
            running::Command {
                program: cmd,
                user,
                cwd: None,
                env: guest_env(&env, env_file.as_deref())?,
                terminal: has_terminal(),
                stdin,
            },
        ),
        Commands::Pause { file } => boxes::pause(&file),
        Commands::Resume {
            file,
            work,
            read_only,
            trust,
            stdin,
        } => {
            boxes::is_to_resume(&file)?;
            cmd_open(
                &file,
                Start {
                    start: BoxArgs::default(),
                    work,
                    read_only,
                    no_work: false,
                    trust,
                    anew: false,
                },
                running::Command {
                    program: vec![],
                    user: None,
                    cwd: None,
                    env: vec![],
                    terminal: has_terminal(),
                    stdin,
                },
            )
        }
        Commands::Status { file, json } => boxes::status(&file, json),
        Commands::Stop { file, timeout } => boxes::stop(&file, timeout),
        Commands::Snapshot {
            file,
            name,
            delete,
            json,
        } => boxes::snapshot(&file, name, delete, json),
        Commands::Restore { file, name } => boxes::restore(&file, &name),
        Commands::Backup {
            file,
            place: Some(place),
            keep,
            json,
        } => boxes::backup(&file, &place, keep, json),
        Commands::Backup { file, json, .. } => boxes::backups(&file, json),
        Commands::Fetch { from, file } => boxes::fetch(&from, file),
        Commands::Set {
            file,
            start,
            no_hosts,
            no_ports,
            trust,
        } => boxes::set(&file, start, no_hosts, no_ports, trust),
        Commands::Pack { schema: true, .. } => {
            print!("{}", pack::SCHEMA);
            Ok(0)
        }
        Commands::Pack {
            vm,
            add,
            run,
            output,
            into,
            sign,
            timeout_ms,
            args,
            file,
            from,
            refresh,
            schema: _,
        } => {
            let options = pack::Options {
                from,
                steps: Vec::new(),
                given: pack::Given::default(),
                not: Vec::new(),
                cache: PathBuf::new(),
                refresh,
                add,
                run,
                output: output.unwrap_or_default(),
                into,
                sign,
                timeout_ms,
                args,
            };
            pack::command(vm, file, options)
        }
        Commands::EmbedFiles { vm, dir } => guest::embed_files(vm, dir),
        Commands::CoreId => {
            println!("{}", pocketbox::CORE_ID);
            Ok(0)
        }
        Commands::Licenses => {
            licenses::print(pack::is_packed()?)?;
            Ok(0)
        }
        Commands::FetchGuest { vm } => guest::fetch(vm),
        Commands::Images { cache_dir } => guest::images(cache_dir),
        Commands::Exec {
            vm,
            user,
            cwd,
            env,
            timeout_ms,
            stdin,
            json,
            show_diff,
            commit_cow,
            cmd,
        } => exec::exec(
            vm, user, cwd, env, timeout_ms, stdin, json, show_diff, commit_cow, cmd,
        ),
        Commands::Shell { vm, user, cwd, cmd } => exec::shell(vm, user, cwd, cmd),
        Commands::Serve { vm } => serve::run(vm),
        Commands::Mcp { vm, snapshot_dir } => {
            let cfg = vm.to_vm_config()?;
            unkernel_rs::mcp::run_mcp_stdio_in(cfg, snapshot_dir)?;
            Ok(0)
        }
        Commands::WrapMcp {
            vm,
            setup,
            user,
            cwd,
            env,
            cmd,
        } => exec::wrap_mcp(vm, setup, user, cwd, env, cmd),
        Commands::AuditPkg {
            vm,
            ecosystem,
            package,
            cmd,
            json,
        } => audit::run(vm, ecosystem, package, cmd, json),
        Commands::Bench { vm, json } => bench::run(vm, json),
        Commands::Lab {
            vm,
            nodes,
            node_names,
            pcap,
            run_steps,
            json,
        } => lab::run(vm, nodes, node_names, pcap, run_steps, json),
        Commands::Replay { dir, action } => replay::run(dir, action),
    }
}

fn has_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

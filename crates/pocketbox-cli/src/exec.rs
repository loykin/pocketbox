//! `exec`, `shell` and `wrap-mcp`: one command in a VM that is forgotten.

use crate::args::CommonVmArgs;
use crate::pack;
use crate::terminal::{RawModeGuard, terminal_size};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use unkernel_rs::ExecOptions;
use wasmtime::{Result, bail};

#[allow(clippy::too_many_arguments)]
pub fn exec(
    vm_args: CommonVmArgs,
    user: Option<String>,
    cwd: Option<String>,
    env_pairs: Vec<String>,
    timeout_ms: u64,
    read_stdin: bool,
    json: bool,
    show_diff: bool,
    commit_cow: bool,
    cmd: Vec<String>,
) -> Result<i32> {
    let mut env = BTreeMap::new();
    for pair in env_pairs {
        let Some((k, v)) = pair.split_once('=') else {
            bail!("invalid --env {pair:?} (expected KEY=VAL)");
        };
        env.insert(k.to_string(), v.to_string());
    }
    let (user, cwd) = with_given(&vm_args, &mut env, user, cwd);

    let stdin_bytes = if read_stdin {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf)?;
        Some(buf)
    } else {
        None
    };

    let vm = vm_args.boot()?;

    let mut exec_opts = ExecOptions::new(&cmd[0], &cmd[1..]);
    exec_opts.user = user;
    exec_opts.cwd = cwd;
    exec_opts.env = env;
    exec_opts.stdin = stdin_bytes;
    exec_opts.timeout_ms = Some(timeout_ms);

    let res = if json {
        vm.exec(&exec_opts)?
    } else {
        vm.exec_streaming(&exec_opts, &mut |stderr, bytes| {
            if stderr {
                io::stderr().write_all(bytes)
            } else {
                let mut out = io::stdout().lock();
                out.write_all(bytes)?;
                out.flush()
            }
        })?
    };
    let timings = vm.timings();
    let jit = vm.jit_stats();
    let sb = vm.sandbox_status().clone();
    let cow_diffs = vm.diff_all_workspaces();
    let code = res
        .exit_code
        .unwrap_or_else(|| res.signal.map(|s| 128 + s).unwrap_or(1));
    let mut committed = false;
    if commit_cow && code == 0 && !cow_diffs.is_empty() {
        for d in &cow_diffs {
            vm.commit_workspace(&d.guest_path)?;
        }
        committed = true;
    }
    vm.shutdown();

    if json {
        let payload = serde_json::json!({
            "stdout": res.stdout_lossy(),
            "stderr": res.stderr_lossy(),
            "exit_code": res.exit_code,
            "signal": res.signal,
            "pid": res.pid,
            "timings": timings,
            "jit": jit,
            "workspace_diffs": cow_diffs,
            "committed": committed,
            "sandbox": {
                "enabled": sb.enabled,
                "landlock_abi": sb.landlock_abi,
                "net_blocked": sb.net_blocked,
                "reason": sb.reason,
            }
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let mut err = io::stderr().lock();
        if show_diff {
            for d in &cow_diffs {
                let status = if committed { "committed" } else { "staged" };
                let _ = writeln!(
                    err,
                    "[pocketbox :cow {} ({})]: +{} ~{} -{}",
                    d.guest_path,
                    status,
                    d.created.len(),
                    d.modified.len(),
                    d.deleted.len()
                );
                for p in &d.created {
                    let _ = writeln!(err, "  + {p}");
                }
                for p in &d.modified {
                    let _ = writeln!(err, "  ~ {p}");
                }
                for p in &d.deleted {
                    let _ = writeln!(err, "  - {p}");
                }
            }
        }
        err.flush()?;
    }

    Ok(code)
}

/// Adds what the Linux of this executable has for commands that are given nothing else.
fn with_given(
    vm: &CommonVmArgs,
    env: &mut BTreeMap<String, String>,
    user: Option<String>,
    cwd: Option<String>,
) -> (Option<String>, Option<String>) {
    // Another image is another Linux.
    let Some(given) = pack::given().filter(|_| vm.image.is_none()) else {
        return (user, cwd);
    };
    for (name, value) in &given.env {
        env.entry(name.clone()).or_insert_with(|| value.clone());
    }
    (user.or(given.user.clone()), cwd.or(given.workdir.clone()))
}

pub fn wrap_mcp(
    vm_args: CommonVmArgs,
    setup: Option<String>,
    user: Option<String>,
    cwd: Option<String>,
    env: Vec<String>,
    cmd: Vec<String>,
) -> Result<i32> {
    let vm = vm_args.boot()?;

    if let Some(setup_cmd) = setup {
        let mut s_opts = ExecOptions::shell(setup_cmd);
        s_opts.user = Some("root".to_string());
        s_opts.timeout_ms = Some(180_000);
        let res = vm.exec(&s_opts)?;
        // Never pollute stdout (reserved strictly for JSON-RPC 2.0 MCP frames)
        if !res.stdout.is_empty() {
            let _ = io::stderr().write_all(&res.stdout);
        }
        if !res.stderr.is_empty() {
            let _ = io::stderr().write_all(&res.stderr);
        }
        if res.exit_code != Some(0) {
            vm.shutdown();
            wasmtime::bail!(
                "wrap-mcp --setup command failed with exit={:?}",
                res.exit_code
            );
        }
    }

    let mut opts = ExecOptions::new(&cmd[0], &cmd[1..]);
    opts.user = user;
    opts.cwd = cwd;
    opts.timeout_ms = None;
    for pair in env {
        if let Some((k, v)) = pair.split_once('=') {
            opts.env.insert(k.to_string(), v.to_string());
        }
    }
    (opts.user, opts.cwd) = with_given(&vm_args, &mut opts.env, opts.user, opts.cwd);

    let code = vm.run_stdio_pipes(&opts)?;
    vm.shutdown();
    Ok(code)
}

pub fn shell(
    vm_args: CommonVmArgs,
    user: Option<String>,
    cwd: Option<String>,
    cmd: Vec<String>,
) -> Result<i32> {
    let mut env = BTreeMap::new();
    let (user, cwd) = with_given(&vm_args, &mut env, user, cwd);
    let vm = vm_args.boot()?;
    let (cols, rows) = terminal_size();
    let mut cmd = cmd;
    if !cmd.is_empty() && !env.is_empty() {
        // The shell of a user has them from its profile.
        let env = env.iter().map(|(name, value)| format!("{name}={value}"));
        let before = [pack::BUSYBOX.into(), "env".into()].into_iter().chain(env);
        cmd.splice(0..0, before.collect::<Vec<_>>());
    }

    #[cfg(any(unix, windows))]
    let _raw = RawModeGuard::enter();

    let code = vm.interactive_pty(
        cols,
        rows,
        user.as_deref(),
        cwd.as_deref(),
        cmd.first().map(|c| &c[..]),
        cmd.get(1..).unwrap_or_default(),
    )?;
    vm.shutdown();
    Ok(code)
}

//! `replay`: the recorded memory of a VM.

use crate::args::ReplayAction;
use crate::terminal::{RawModeGuard, terminal_size};
use std::io::{self, Write};
use std::path::PathBuf;
use unkernel_rs::{ExecOptions, RamSnapshot, RestoreOptions, TimelineConfig, TimelineRecorder};
use wasmtime::{Result, bail};

pub fn run(dir: PathBuf, action: ReplayAction) -> Result<i32> {
    let mut rec = TimelineRecorder::open(TimelineConfig::new(&dir))?;
    match action {
        ReplayAction::List => {
            let stats = rec.stats();
            println!(
                "{:<6} {:<8} {:<8} {:<6} {:<10} LABEL",
                "STEP", "PARENT", "KIND", "EXIT", "RAM"
            );
            for s in rec.steps() {
                let parent = s
                    .parent_step
                    .map(|p| format!("#{p}"))
                    .unwrap_or_else(|| "-".into());
                let exit = s
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into());
                let ram = if s.ram_file.is_some() {
                    format!("{:.2} MiB", s.ram_bytes as f64 / (1024.0 * 1024.0))
                } else if s.ram_pruned {
                    "pruned".into()
                } else {
                    "-".into()
                };
                println!(
                    "#{:<5} {:<8} {:<8} {:<6} {:<10} {}",
                    s.step, parent, s.kind, exit, ram, s.label
                );
            }
            println!(
                "\nSteps: {} | Live RAM blobs: {} ({:.2} MiB / {:.2} MiB budget) | Pruned: {}",
                stats.steps_count,
                stats.ram_blobs,
                stats.total_ram_bytes as f64 / (1024.0 * 1024.0),
                stats.max_bytes as f64 / (1024.0 * 1024.0),
                stats.pruned_blobs
            );
            Ok(0)
        }
        ReplayAction::Inspect { step, json } => {
            let Some(st) = rec.get_step(step) else {
                bail!("timeline step #{step} not found");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(st)?);
            } else {
                println!("Step #{} ({})", st.step, st.kind);
                if let Some(p) = st.parent_step {
                    println!("  Parent: #{p}");
                }
                println!("  Label:  {}", st.label);
                if let Some(ref c) = st.cmd {
                    println!("  Cmd:    {c}");
                }
                if let Some(code) = st.exit_code {
                    println!("  Exit:   {code} ({} ms)", st.duration_ms);
                }
                println!("  Procs:  {}", st.procs_count);
                if let Some(ref f) = st.ram_file {
                    println!(
                        "  RAM:    {f} ({:.2} MiB)",
                        st.ram_bytes as f64 / (1024.0 * 1024.0)
                    );
                } else if st.ram_pruned {
                    println!("  RAM:    pruned");
                }
                if !st.workspace_changes.is_empty() {
                    println!("  Files:  {}", st.workspace_changes.join(", "));
                }
                if !st.stdout_preview.is_empty() {
                    println!("  Stdout:\n{}", st.stdout_preview);
                }
                if !st.stderr_preview.is_empty() {
                    println!("  Stderr:\n{}", st.stderr_preview);
                }
            }
            Ok(0)
        }
        ReplayAction::Fork { step, vm, cmd } => {
            let path = rec.ram_snapshot_path(step)?;
            let local_cfg = vm.to_vm_config()?;
            let snap = RamSnapshot::load_with_config(&path, &local_cfg)?;
            let mut opts = RestoreOptions::new()
                .net(local_cfg.net.clone())
                .monitor(local_cfg.monitor.clone())
                .mounts(local_cfg.mounts.clone())
                .offline(local_cfg.offline);
            if let Some(t) = local_cfg.vm_timeout {
                opts = opts.vm_timeout(t);
            }
            let restored = snap.restore_with_options(opts)?;
            drop(snap);
            if cmd.is_empty() {
                let (cols, rows) = terminal_size();
                #[cfg(any(unix, windows))]
                let _raw = RawModeGuard::enter();
                let code = restored.interactive_pty(cols, rows, None, None, None, &[])?;
                restored.shutdown();
                Ok(code)
            } else {
                let res = restored.exec(&ExecOptions::new(&cmd[0], &cmd[1..]))?;
                io::stdout().write_all(&res.stdout)?;
                io::stderr().write_all(&res.stderr)?;
                restored.shutdown();
                Ok(res
                    .exit_code
                    .unwrap_or_else(|| res.signal.map(|s| 128 + s).unwrap_or(1)))
            }
        }
        ReplayAction::Prune { keep } => {
            let (deleted, freed) = rec.prune_all_blobs(keep)?;
            println!(
                "Pruned {deleted} snapshot(s), freed {:.2} MiB.",
                freed as f64 / (1024.0 * 1024.0)
            );
            Ok(0)
        }
        ReplayAction::DiffRam {
            step_a,
            step_b,
            json,
        } => {
            let path_a = rec.ram_snapshot_path(step_a)?;
            let path_b = rec.ram_snapshot_path(step_b)?;
            let report = unkernel_rs::diff_ram_files(&path_a, &path_b)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "RAM Diff #{} -> #{} ({} ms, {} MiB guest RAM)",
                    step_a,
                    step_b,
                    report.elapsed_ms,
                    report.memory_bytes / (1024 * 1024)
                );
                println!(
                    "Pages (4 KiB): {} -> {} | added={} removed={} modified={} | dirty={} ({} KiB)",
                    report.pages.pages_before,
                    report.pages.pages_after,
                    report.pages.added_pages,
                    report.pages.removed_pages,
                    report.pages.modified_pages,
                    report.pages.dirty_pages,
                    report.pages.dirty_kib
                );
                println!(
                    "Processes: {} -> {} | new={} exited={}",
                    report.processes_before,
                    report.processes_after,
                    report.new_processes.len(),
                    report.exited_processes.len()
                );
                if !report.new_processes.is_empty() {
                    println!("\nNew processes:");
                    for p in &report.new_processes {
                        println!(
                            "  PID {:<5} TGID {:<5} PPID {:<5} {}",
                            p.pid, p.tgid, p.ppid, p.comm
                        );
                    }
                }
                if !report.exited_processes.is_empty() {
                    println!("\nExited processes:");
                    for p in &report.exited_processes {
                        println!(
                            "  PID {:<5} TGID {:<5} PPID {:<5} {}",
                            p.pid, p.tgid, p.ppid, p.comm
                        );
                    }
                }
                if !report.artifacts.is_empty() {
                    println!("\nArtifacts ({}):", report.artifacts.len());
                    for a in &report.artifacts {
                        println!(
                            "  [{}] @ {} (page {}): {}",
                            a.kind, a.phys_addr, a.page_index, a.preview
                        );
                    }
                }
            }
            Ok(0)
        }
    }
}

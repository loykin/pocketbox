//! `serve`: a VM for a program that asks with a line of JSON each.

use crate::args::CommonVmArgs;
use crate::lines::{BoundedLine, MAX_STDIN_LINE_BYTES, read_bounded_line};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use unkernel_rs::{
    ApprovalDecision, ExecOptions, RamSnapshot, RestoreOptions, StepMeta, TimelineConfig,
    TimelineRecorder, Vm, VmSnapshot,
};
use wasmtime::Result;

const MAX_SERVE_WORKERS: usize = 32;
const MAX_SERVE_SNAPSHOTS: usize = 64;

#[derive(Deserialize)]
struct ServeRequest {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    shutdown: bool,
    #[serde(default)]
    pause: bool,
    #[serde(default)]
    resume: bool,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    procs: bool,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    discard: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    restore: Option<String>,
    #[serde(default)]
    checkpoint: Option<String>,
    #[serde(default)]
    rewind: Option<u64>,
    #[serde(default)]
    timeline: bool,
    #[serde(default)]
    timeline_prune: bool,
    #[serde(default)]
    timeline_keep: Option<usize>,
    #[serde(default)]
    diff_ram: Option<[u64; 2]>,
    #[serde(default)]
    approve: Option<u64>,
    #[serde(default)]
    decision: Option<ApprovalDecision>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Serialize)]
struct ServeResponse {
    id: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint_step: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ram_bytes: Option<u64>,
}

fn write_json_line(out: &Arc<Mutex<io::Stdout>>, value: &impl Serialize) -> Result<()> {
    let line = serde_json::to_string(value)?;
    let mut guard = out.lock().unwrap();
    writeln!(guard, "{line}")?;
    guard.flush()?;
    Ok(())
}

pub fn run(vm_args: CommonVmArgs) -> Result<i32> {
    let out = Arc::new(Mutex::new(io::stdout()));
    let ready_gate = Arc::new(AtomicBool::new(false));
    let cfg = vm_args.to_vm_config_with_serve_out(Some(out.clone()), Some(ready_gate.clone()))?;
    let mut vm = Arc::new(Vm::boot(cfg)?);
    let vm_gen = Arc::new(AtomicU64::new(0));
    let mut snapshots: HashMap<String, VmSnapshot> = HashMap::new();
    let timeline = if let Some(ref tl_dir) = vm_args.timeline {
        let mut tl_cfg = TimelineConfig::new(tl_dir);
        tl_cfg.max_steps = vm_args.timeline_max_steps;
        tl_cfg.max_bytes = vm_args.timeline_max_mb.saturating_mul(1024 * 1024);
        let mut rec = TimelineRecorder::open(tl_cfg)?;
        if rec.steps().is_empty() {
            let _ = rec.record_step(
                &vm,
                StepMeta {
                    kind: "boot".into(),
                    label: "clean boot".into(),
                    capture_ram: true,
                    ..StepMeta::default()
                },
            );
        }
        Some(Arc::new(Mutex::new(rec)))
    } else {
        None
    };
    let timings = vm.timings();
    let sb = vm.sandbox_status().clone();

    let mut ready = serde_json::json!({
        "ready": true,
        "timings": timings,
        "vmi_calibrated": vm.vmi_offsets().is_some(),
        "sandbox": {
            "enabled": sb.enabled,
            "landlock_abi": sb.landlock_abi,
            "net_blocked": sb.net_blocked,
        },
        "monitor": {
            "audit": vm_args.audit,
            "ask_net": vm_args.ask_net,
            "ask_fs_write": vm_args.ask_fs_write,
            "ask_sensitive": vm_args.ask_sensitive,
            "freeze_on_ask": vm_args.freeze_on_ask,
        }
    });
    if let Some(ref tl) = timeline {
        ready["timeline"] = serde_json::to_value(tl.lock().unwrap().stats())?;
    }
    write_json_line(&out, &ready)?;
    ready_gate.store(true, Ordering::Release);

    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    loop {
        let line = match read_bounded_line(&mut reader, MAX_STDIN_LINE_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let resp = ServeResponse {
                    id: None,
                    stdout: None,
                    stderr: None,
                    exit_code: None,
                    signal: None,
                    error: Some(format!(
                        "request line exceeds {} MiB limit",
                        MAX_STDIN_LINE_BYTES / (1024 * 1024)
                    )),
                    checkpoint_step: None,
                    ram_bytes: None,
                };
                write_json_line(&out, &resp)?;
                continue;
            }
            BoundedLine::Line(l) => l,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        workers.retain(|h| !h.is_finished());

        let req: ServeRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = ServeResponse {
                    id: None,
                    stdout: None,
                    stderr: None,
                    exit_code: None,
                    signal: None,
                    error: Some(format!("invalid JSON: {e}")),
                    checkpoint_step: None,
                    ram_bytes: None,
                };
                write_json_line(&out, &resp)?;
                continue;
            }
        };
        if req.shutdown {
            break;
        }
        if req.pause {
            let changed = vm.pause();
            let resp = serde_json::json!({
                "id": req.id,
                "ok": true,
                "paused": vm.is_paused(),
                "changed": changed,
            });
            write_json_line(&out, &resp)?;
            continue;
        }
        if req.resume {
            let paused_ms = vm.resume();
            let resp = serde_json::json!({
                "id": req.id,
                "ok": true,
                "paused": vm.is_paused(),
                "paused_ms": paused_ms,
            });
            write_json_line(&out, &resp)?;
            continue;
        }
        if req.pending {
            let pending = vm.pending_approvals();
            let resp = serde_json::json!({
                "id": req.id,
                "ok": true,
                "pending": pending,
            });
            write_json_line(&out, &resp)?;
            continue;
        }
        if req.procs {
            let procs = vm.active_processes();
            let resp = serde_json::json!({
                "id": req.id,
                "ok": true,
                "paused": vm.is_paused(),
                "vmi_calibrated": vm.vmi_offsets().is_some(),
                "procs": procs,
            });
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(guest_path) = req.diff {
            let resp = if guest_path == "*" || guest_path.is_empty() {
                serde_json::json!({
                    "id": req.id,
                    "ok": true,
                    "diffs": vm.diff_all_workspaces(),
                })
            } else {
                match vm.workspace_diff(&guest_path) {
                    Ok(diff) => serde_json::json!({
                        "id": req.id,
                        "ok": true,
                        "diff": diff,
                    }),
                    Err(e) => serde_json::json!({
                        "id": req.id,
                        "ok": false,
                        "error": format!("{e:#}"),
                    }),
                }
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(guest_path) = req.discard {
            let resp = match vm.discard_workspace(&guest_path) {
                Ok(()) => serde_json::json!({
                    "id": req.id,
                    "ok": true,
                    "guest_path": guest_path,
                }),
                Err(e) => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": format!("{e:#}"),
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(guest_path) = req.commit {
            let resp = match vm.commit_workspace(&guest_path) {
                Ok(diff) => serde_json::json!({
                    "id": req.id,
                    "ok": true,
                    "diff": diff,
                }),
                Err(e) => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": format!("{e:#}"),
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(name) = req.snapshot {
            let resp = if !snapshots.contains_key(&name) && snapshots.len() >= MAX_SERVE_SNAPSHOTS {
                serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": format!("snapshot limit reached (max {MAX_SERVE_SNAPSHOTS})"),
                })
            } else {
                match vm.snapshot() {
                    Ok(snap) => {
                        let dirty_bytes = snap.disk.as_ref().map(|d| d.dirty_bytes()).unwrap_or(0);
                        let workspaces = snap.workspaces.len();
                        snapshots.insert(name.clone(), snap);
                        serde_json::json!({
                            "id": req.id,
                            "ok": true,
                            "snapshot": name,
                            "dirty_disk_bytes": dirty_bytes,
                            "cow_workspaces": workspaces,
                        })
                    }
                    Err(e) => serde_json::json!({
                        "id": req.id,
                        "ok": false,
                        "error": format!("{e:#}"),
                    }),
                }
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(name) = req.restore {
            let resp = match snapshots.get(&name).cloned() {
                Some(snap) => match vm_args
                    .to_vm_config_with_serve_out(Some(out.clone()), Some(ready_gate.clone()))
                {
                    Ok(mon_base) => match snap.boot_branch(None, Some(mon_base.monitor)) {
                        Ok(branch_vm) => {
                            let timings = branch_vm.timings();
                            let vmi_calibrated = branch_vm.vmi_offsets().is_some();
                            vm_gen.fetch_add(1, Ordering::AcqRel);
                            let old_vm = std::mem::replace(&mut vm, Arc::new(branch_vm));
                            if old_vm.is_paused() || !old_vm.pending_approvals().is_empty() {
                                old_vm.monitor().shutdown();
                            }
                            old_vm.shutdown();
                            serde_json::json!({
                                "id": req.id,
                                "ok": true,
                                "restored": name,
                                "vmi_calibrated": vmi_calibrated,
                                "timings": timings,
                            })
                        }
                        Err(e) => serde_json::json!({
                            "id": req.id,
                            "ok": false,
                            "error": format!("branch boot failed: {e:#}"),
                        }),
                    },
                    Err(e) => serde_json::json!({
                        "id": req.id,
                        "ok": false,
                        "error": format!("{e:#}"),
                    }),
                },
                None => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": format!("unknown snapshot {name:?}"),
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if req.timeline {
            let resp = match &timeline {
                Some(tl) => {
                    let rec = tl.lock().unwrap();
                    serde_json::json!({
                        "id": req.id,
                        "ok": true,
                        "steps": rec.steps(),
                        "stats": rec.stats(),
                    })
                }
                None => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "timeline recording is not enabled (start serve with --timeline DIR)",
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if req.timeline_prune {
            let keep = req.timeline_keep.unwrap_or(0);
            let resp = match &timeline {
                Some(tl) => {
                    let mut rec = tl.lock().unwrap();
                    match rec.prune_all_blobs(keep) {
                        Ok((pruned, freed_bytes)) => serde_json::json!({
                            "id": req.id,
                            "ok": true,
                            "pruned": pruned,
                            "freed_bytes": freed_bytes,
                            "stats": rec.stats(),
                        }),
                        Err(e) => serde_json::json!({
                            "id": req.id,
                            "ok": false,
                            "error": format!("{e:#}"),
                        }),
                    }
                }
                None => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "timeline recording is not enabled",
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some([step_a, step_b]) = req.diff_ram {
            let resp = match &timeline {
                Some(tl) => {
                    let paths = {
                        let rec = tl.lock().unwrap();
                        rec.ram_snapshot_path(step_a)
                            .and_then(|pa| rec.ram_snapshot_path(step_b).map(|pb| (pa, pb)))
                    };
                    match paths {
                        Ok((path_a, path_b)) => match unkernel_rs::diff_ram_files(&path_a, &path_b)
                        {
                            Ok(report) => serde_json::json!({
                                "id": req.id,
                                "ok": true,
                                "step_a": step_a,
                                "step_b": step_b,
                                "report": report,
                            }),
                            Err(e) => serde_json::json!({
                                "id": req.id,
                                "ok": false,
                                "error": format!("{e:#}"),
                            }),
                        },
                        Err(e) => serde_json::json!({
                            "id": req.id,
                            "ok": false,
                            "error": format!("{e:#}"),
                        }),
                    }
                }
                None => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "timeline recording is not enabled (start serve with --timeline DIR)",
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(label) = req.checkpoint {
            let resp = match &timeline {
                Some(tl) => {
                    let mut rec = tl.lock().unwrap();
                    let lbl = if label.trim().is_empty() {
                        "manual checkpoint".to_string()
                    } else {
                        label
                    };
                    match rec.record_step(
                        &vm,
                        StepMeta {
                            kind: "manual".into(),
                            label: lbl,
                            capture_ram: true,
                            ..StepMeta::default()
                        },
                    ) {
                        Ok(step) => serde_json::json!({
                            "id": req.id,
                            "ok": true,
                            "step": step,
                            "stats": rec.stats(),
                        }),
                        Err(e) => serde_json::json!({
                            "id": req.id,
                            "ok": false,
                            "error": format!("{e:#}"),
                        }),
                    }
                }
                None => serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "timeline recording is not enabled (start serve with --timeline DIR)",
                }),
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(target_step) = req.rewind {
            workers.retain(|h| !h.is_finished());
            let resp = if !workers.is_empty() {
                serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "cannot rewind while commands are running",
                })
            } else if let Some(ref tl) = timeline {
                let path_res = tl.lock().unwrap().ram_snapshot_path(target_step);
                match path_res {
                    Ok(path) => match vm_args
                        .to_vm_config_with_serve_out(Some(out.clone()), Some(ready_gate.clone()))
                    {
                        Ok(fresh_cfg) => {
                            let t_restore = Instant::now();
                            match RamSnapshot::load_with_config(&path, &fresh_cfg) {
                                Ok(snap) => {
                                    let mut restore_opts = RestoreOptions::new()
                                        .net(fresh_cfg.net.clone())
                                        .monitor(fresh_cfg.monitor.clone())
                                        .mounts(fresh_cfg.mounts.clone())
                                        .offline(fresh_cfg.offline);
                                    if let Some(t) = fresh_cfg.vm_timeout {
                                        restore_opts = restore_opts.vm_timeout(t);
                                    }
                                    let branch_res = snap.restore_with_options(restore_opts);
                                    drop(snap); // Immediately free loaded snapshot buffers.
                                    match branch_res {
                                        Ok(branch_vm) => {
                                            let restore_ms = t_restore.elapsed().as_millis() as u64;
                                            let vmi_calibrated = branch_vm.vmi_offsets().is_some();
                                            vm_gen.fetch_add(1, Ordering::AcqRel);
                                            let old_vm =
                                                std::mem::replace(&mut vm, Arc::new(branch_vm));
                                            if old_vm.is_paused()
                                                || !old_vm.pending_approvals().is_empty()
                                            {
                                                old_vm.monitor().shutdown();
                                            }
                                            old_vm.shutdown();
                                            let mut rec = tl.lock().unwrap();
                                            let new_step = rec
                                                .record_rewind(target_step, restore_ms)
                                                .ok()
                                                .map(|s| s.step);
                                            serde_json::json!({
                                                "id": req.id,
                                                "ok": true,
                                                "restored_step": target_step,
                                                "new_step": new_step,
                                                "restore_ms": restore_ms,
                                                "vmi_calibrated": vmi_calibrated,
                                                "stats": rec.stats(),
                                            })
                                        }
                                        Err(e) => serde_json::json!({
                                            "id": req.id,
                                            "ok": false,
                                            "error": format!("rewind restore failed: {e:#}"),
                                        }),
                                    }
                                }
                                Err(e) => serde_json::json!({
                                    "id": req.id,
                                    "ok": false,
                                    "error": format!("load RAM snapshot failed: {e:#}"),
                                }),
                            }
                        }
                        Err(e) => serde_json::json!({
                            "id": req.id,
                            "ok": false,
                            "error": format!("{e:#}"),
                        }),
                    },
                    Err(e) => serde_json::json!({
                        "id": req.id,
                        "ok": false,
                        "error": format!("{e:#}"),
                    }),
                }
            } else {
                serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "timeline recording is not enabled (start serve with --timeline DIR)",
                })
            };
            write_json_line(&out, &resp)?;
            continue;
        }
        if let Some(approval_id) = req.approve {
            let Some(decision) = req.decision else {
                let resp = serde_json::json!({
                    "id": req.id,
                    "ok": false,
                    "error": "missing 'decision' (allow_once|allow_always|deny_once|deny_always)",
                });
                write_json_line(&out, &resp)?;
                continue;
            };
            let ok = vm.resolve_approval(approval_id, decision);
            let resp = serde_json::json!({
                "id": req.id,
                "ok": ok,
                "approval_id": approval_id,
                "decision": decision,
                "error": if ok { None } else { Some(format!("no pending approval #{approval_id}")) },
            });
            write_json_line(&out, &resp)?;
            continue;
        }

        let cmd_desc = req.cmd.clone().or_else(|| {
            req.program
                .as_ref()
                .map(|p| format!("{p} {}", req.args.join(" ")).trim().to_string())
        });
        let mut opts = if let Some(prog) = req.program {
            ExecOptions::new(prog, req.args)
        } else if let Some(cmd) = req.cmd {
            ExecOptions::shell(cmd)
        } else {
            let resp = ServeResponse {
                id: req.id,
                stdout: None,
                stderr: None,
                exit_code: None,
                signal: None,
                error: Some(
                    "request must include 'cmd', 'program', 'procs', 'diff', 'discard', 'commit', 'snapshot', 'restore', 'checkpoint', 'rewind', 'timeline', 'timeline_prune', 'diff_ram', 'approve', 'pause', 'resume', 'pending', or 'shutdown'"
                        .into(),
                ),
                checkpoint_step: None,
                ram_bytes: None,
            };
            write_json_line(&out, &resp)?;
            continue;
        };
        opts.cwd = req.cwd;
        opts.user = req.user;
        opts.env = req.env;
        opts.stdin = req.input.map(|s| s.into_bytes());
        opts.timeout_ms = req.timeout_ms.or(Some(30_000));

        workers.retain(|h| !h.is_finished());
        if workers.len() >= MAX_SERVE_WORKERS {
            let resp = ServeResponse {
                id: req.id,
                stdout: None,
                stderr: None,
                exit_code: None,
                signal: None,
                error: Some(format!(
                    "too many concurrent exec requests (limit {MAX_SERVE_WORKERS})"
                )),
                checkpoint_step: None,
                ram_bytes: None,
            };
            write_json_line(&out, &resp)?;
            continue;
        }

        let vm_w = vm.clone();
        let out_w = out.clone();
        let tl_w = timeline.clone();
        let gen_w = vm_gen.clone();
        let my_gen = vm_gen.load(Ordering::Acquire);
        let req_id = req.id;
        let handle = std::thread::Builder::new()
            .name("serve-exec".into())
            .spawn(move || {
                let t0 = Instant::now();
                let resp = match vm_w.exec(&opts) {
                    Ok(r) => {
                        let duration_ms = t0.elapsed().as_millis() as u64;
                        // The response owns these buffers. Keep the lossy conversion
                        // for non-UTF-8 output without copying valid strings.
                        let text = |bytes| {
                            String::from_utf8(bytes).unwrap_or_else(|e| {
                                String::from_utf8_lossy(e.as_bytes()).into_owned()
                            })
                        };
                        let stdout = text(r.stdout);
                        let stderr = text(r.stderr);
                        let mut checkpoint_step = None;
                        let mut ram_bytes = None;
                        if let Some(ref tl) = tl_w
                            && gen_w.load(Ordering::Acquire) == my_gen
                        {
                            let mut rec = tl.lock().unwrap();
                            let label = cmd_desc.as_deref().unwrap_or("exec").to_string();
                            let meta = StepMeta {
                                kind: "exec".into(),
                                label,
                                cmd: cmd_desc.clone(),
                                exit_code: r.exit_code,
                                signal: r.signal,
                                duration_ms,
                                stdout: stdout.clone(),
                                stderr: stderr.clone(),
                                capture_ram: true,
                            };
                            match rec.record_step(&vm_w, meta.clone()) {
                                Ok(st) => {
                                    checkpoint_step = Some(st.step);
                                    ram_bytes = Some(st.ram_bytes);
                                }
                                Err(_) => {
                                    let mut fallback = meta;
                                    fallback.capture_ram = false;
                                    if let Ok(st) = rec.record_step(&vm_w, fallback) {
                                        checkpoint_step = Some(st.step);
                                        ram_bytes = Some(0);
                                    }
                                }
                            }
                        }
                        ServeResponse {
                            id: req_id,
                            stdout: Some(stdout),
                            stderr: Some(stderr),
                            exit_code: r.exit_code,
                            signal: r.signal,
                            error: None,
                            checkpoint_step,
                            ram_bytes,
                        }
                    }
                    Err(e) => ServeResponse {
                        id: req_id,
                        stdout: None,
                        stderr: None,
                        exit_code: None,
                        signal: None,
                        error: Some(format!("{e:#}")),
                        checkpoint_step: None,
                        ram_bytes: None,
                    },
                };
                let _ = write_json_line(&out_w, &resp);
            })?;
        workers.push(handle);
    }

    if vm.is_paused() || !vm.pending_approvals().is_empty() {
        vm.monitor().shutdown();
    }
    for h in workers {
        let _ = h.join();
    }
    vm.shutdown();
    Ok(0)
}

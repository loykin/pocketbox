//! `bench`: how fast a VM starts and computes here.

use crate::args::CommonVmArgs;
use std::time::Instant;
use unkernel_rs::{ExecOptions, Vm, peak_rss_mib};
use wasmtime::{Result, bail};

pub fn run(vm_args: CommonVmArgs, json: bool) -> Result<i32> {
    // 1. JIT ON benchmark
    let mut cfg_jit = vm_args.to_vm_config()?;
    cfg_jit.jit = true;
    let vm_jit = Vm::boot(cfg_jit)?;
    let timings_jit = vm_jit.timings();

    let mut exec_latencies_ms = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let r = vm_jit.exec(&ExecOptions::new("true", Vec::<String>::new()))?;
        if r.exit_code != Some(0) {
            bail!("exec('true') failed");
        }
        exec_latencies_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let avg_exec_ms = exec_latencies_ms.iter().sum::<f64>() / exec_latencies_ms.len() as f64;

    let t_cpu_jit = Instant::now();
    let r_cpu_jit = vm_jit.exec(&ExecOptions::shell("seq 50000 | sort -r | head -n 1"))?;
    let cpu_jit_ms = t_cpu_jit.elapsed().as_millis() as u64;
    if r_cpu_jit.exit_code != Some(0) || r_cpu_jit.stdout_lossy().trim() != "9999" {
        bail!("JIT benchmark command returned unexpected output");
    }
    let jit_stats = vm_jit.jit_stats();
    let peak_rss = peak_rss_mib();
    vm_jit.shutdown();

    // 2. JIT OFF (interpreter-only) benchmark for apples-to-apples comparison
    let mut cfg_nojit = vm_args.to_vm_config()?;
    cfg_nojit.jit = false;
    cfg_nojit.rebuild_cache = false;
    let vm_nojit = Vm::boot(cfg_nojit)?;
    let t_cpu_nojit = Instant::now();
    let r_cpu_nojit = vm_nojit.exec(&ExecOptions::shell("seq 50000 | sort -r | head -n 1"))?;
    let cpu_nojit_ms = t_cpu_nojit.elapsed().as_millis() as u64;
    if r_cpu_nojit.exit_code != Some(0) {
        bail!("interpreter benchmark failed");
    }
    vm_nojit.shutdown();

    // 3. Native host baseline (when not Landlock-sandboxed)
    let native_ms = if !vm_args.sandbox && !vm_args.require_sandbox {
        let t_nat = Instant::now();
        let ok = std::process::Command::new("sh")
            .args(["-c", "seq 50000 | sort -r | head -n 1 >/dev/null"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            Some(t_nat.elapsed().as_millis() as u64)
        } else {
            None
        }
    } else {
        None
    };

    if json {
        let report = serde_json::json!({
            "timings": timings_jit,
            "exec_true_avg_ms": avg_exec_ms,
            "cpu_sort_50k_jit_ms": cpu_jit_ms,
            "cpu_sort_50k_interpreter_ms": cpu_nojit_ms,
            "cpu_sort_50k_native_ms": native_ms,
            "jit_speedup": (cpu_nojit_ms as f64) / (cpu_jit_ms.max(1) as f64),
            "jit_stats": jit_stats,
            "peak_rss_mib": peak_rss,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "=== pocketbox Benchmark (Alpine / Linux 7.3.8+ aarch64, {} MiB) ===",
            vm_args.mem
        );
        println!(
            "Module load ({}):  {} ms",
            if timings_jit.from_cwasm_cache {
                "reused compiled kernel"
            } else {
                "Cranelift AOT"
            },
            timings_jit.module_load_ms
        );
        println!(
            "Boot -> first exec('true'):   {} ms (total {} ms)",
            timings_jit.ready_ms, timings_jit.total_boot_ms
        );
        println!("exec('true') avg latency:     {avg_exec_ms:.2} ms (5 runs)");
        println!(
            "seq 50000 | sort -r (JIT ON): {} ms ({} blocks, {:.1} ms compile, {} KiB wasm)",
            cpu_jit_ms,
            jit_stats.compiled,
            jit_stats.compile_ms,
            jit_stats.bytes / 1024
        );
        println!("seq 50000 | sort -r (JIT OFF): {} ms", cpu_nojit_ms);
        println!(
            "Cranelift JIT speedup:        {:.2}x",
            (cpu_nojit_ms as f64) / (cpu_jit_ms.max(1) as f64)
        );
        if let Some(n) = native_ms {
            println!("Native host baseline:         {n} ms");
        }
        println!("Peak host RSS (VmHWM):        {peak_rss:.1} MiB");
    }
    Ok(0)
}

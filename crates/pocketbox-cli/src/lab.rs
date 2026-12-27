//! `lab`: several VMs on a network of their own.

use crate::args::CommonVmArgs;
use crate::lines::{BoundedLine, MAX_STDIN_LINE_BYTES, read_bounded_line};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use unkernel_rs::{ExecOptions, SwitchAttachment, VirtualSwitch, Vm};
use wasmtime::{Result, bail};

#[derive(Deserialize)]
struct LabJsonCmd {
    op: String,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    pct: Option<u8>,
    #[serde(default)]
    ms: Option<u64>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub fn run(
    vm_args: CommonVmArgs,
    nodes_count: usize,
    node_names: Vec<String>,
    pcap_path: Option<PathBuf>,
    run_steps: Vec<String>,
    json_mode: bool,
) -> Result<i32> {
    let names: Vec<String> = if !node_names.is_empty() {
        node_names
    } else {
        let n = nodes_count.clamp(1, 32);
        (1..=n).map(|i| format!("node{i}")).collect()
    };
    if names.len() > 32 {
        bail!(
            "lab supports at most 32 nodes per switch (requested {})",
            names.len()
        );
    }

    if names.len() > 1 && vm_args.data_disk.is_some() && !vm_args.disk_ro && !vm_args.disk_snapshot
    {
        bail!("the nodes cannot all write to one --disk: add --disk-snapshot or --disk-ro");
    }

    // Deduplicate & validate node names
    let mut seen = std::collections::HashSet::new();
    for name in &names {
        if name.trim().is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid lab node name {name:?} (allowed: a-z, A-Z, 0-9, -, _)");
        }
        if !seen.insert(name.clone()) {
            bail!("duplicate lab node name {name:?}");
        }
    }

    let switch = VirtualSwitch::new("switch0");
    if let Some(p) = &pcap_path {
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::File::create(p)?;
        switch.attach_pcap(file)?;
    }

    // Compile once so the parallel node boots can use the process-local cache.
    let base_cfg = vm_args.to_vm_config()?;
    Vm::preload(&base_cfg)?;

    // Build shared /etc/hosts block for all lab nodes
    let mut identities: Vec<(String, [u8; 6], [u8; 4])> = Vec::with_capacity(names.len());
    let mut hosts_entries = String::from("127.0.0.1 localhost\n10.0.2.2 gateway\n");
    for (idx, name) in names.iter().enumerate() {
        let (mac, ip) = VirtualSwitch::allocate_identity(idx);
        identities.push((name.clone(), mac, ip));
        hosts_entries.push_str(&format!(
            "{}.{}.{}.{} {}\n",
            ip[0], ip[1], ip[2], ip[3], name
        ));
    }

    // Boot all VMs in parallel on switch0
    let t_lab = Instant::now();
    let mut handles = Vec::with_capacity(identities.len());
    for (name, mac, ip) in &identities {
        let mut cfg = base_cfg.clone();
        cfg.rebuild_cache = false;
        cfg.offline = true; // artifacts already resolved above
        cfg.switch = Some(SwitchAttachment {
            switch: switch.clone(),
            node_name: name.clone(),
            mac: *mac,
            ip: *ip,
        });
        let node_name = name.clone();
        let node_ip = *ip;
        let hosts = hosts_entries.clone();
        let has_uplink = cfg.net.enabled;
        handles.push(std::thread::spawn(move || -> Result<(String, Vm)> {
            let vm = Vm::boot(cfg)?;
            let ip_str = format!(
                "{}.{}.{}.{}",
                node_ip[0], node_ip[1], node_ip[2], node_ip[3]
            );
            let route_cmd = if has_uplink {
                "ip route replace default via 10.0.2.2 dev eth0 2>/dev/null || true; printf 'nameserver 10.0.2.3\\n' > /etc/resolv.conf"
            } else {
                "true"
            };
            let setup_script = format!(
                "hostname {node_name} 2>/dev/null || true; \
                 ip link set lo up 2>/dev/null || true; \
                 ip link set eth0 up 2>/dev/null || true; \
                 ip addr flush dev eth0 2>/dev/null || true; \
                 ip addr add {ip_str}/24 dev eth0 2>/dev/null || true; \
                 {route_cmd}; \
                 cat > /etc/hosts"
            );
            let mut opts = ExecOptions::shell(setup_script);
            opts.user = Some("root".to_string());
            opts.stdin = Some(hosts.into_bytes());
            opts.timeout_ms = Some(10_000);
            let _ = vm.exec(&opts)?;
            Ok((node_name, vm))
        }));
    }

    let mut vms: BTreeMap<String, Vm> = BTreeMap::new();
    for h in handles {
        let (name, vm) = h
            .join()
            .map_err(|_| wasmtime::format_err!("lab boot thread panicked"))??;
        vms.insert(name, vm);
    }
    let boot_ms = t_lab.elapsed().as_millis() as u64;

    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "event": "lab_ready",
                "switch": switch.name(),
                "boot_ms": boot_ms,
                "pcap": pcap_path.as_ref().map(|p| p.display().to_string()),
                "ports": switch.port_stats(),
            }))?
        );
    } else {
        eprintln!(
            "[pocketbox lab] switch0 ready ({} nodes booted in {} ms{})",
            vms.len(),
            boot_ms,
            pcap_path
                .as_ref()
                .map(|p| format!(", pcap={}", p.display()))
                .unwrap_or_default()
        );
        for st in switch.port_stats() {
            eprintln!(
                "  port {}: {:<12} {:<12} mac={} link={} uplink={}",
                st.port_id,
                st.node,
                st.ip,
                st.mac,
                if st.link_up { "up" } else { "cut" },
                if st.has_uplink { "nat" } else { "airgap" }
            );
        }
    }

    let mut final_exit = 0i32;

    if !run_steps.is_empty() {
        for step in &run_steps {
            let code = execute_lab_step(&vms, &switch, step, json_mode)?;
            if code != 0 {
                final_exit = code;
            }
        }
    } else {
        if !json_mode {
            eprintln!(
                "[pocketbox lab] commands: exec <node> <cmd> | cut <node> | reconnect <node> | drop <node> <pct> | delay <node> <ms> | stats | macs | quit (or JSON lines)"
            );
        }
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            let line = match read_bounded_line(&mut reader, MAX_STDIN_LINE_BYTES)? {
                BoundedLine::Eof => break,
                BoundedLine::TooLong => {
                    if json_mode {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "error": format!("input line exceeds {} MiB limit", MAX_STDIN_LINE_BYTES / (1024 * 1024))
                            }))?
                        );
                    } else {
                        eprintln!("input line exceeds limit");
                    }
                    continue;
                }
                BoundedLine::Line(l) => l,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "quit" || trimmed == "exit" {
                break;
            }
            if trimmed.starts_with('{') {
                let req: LabJsonCmd = match serde_json::from_str(trimmed) {
                    Ok(r) => r,
                    Err(e) => {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({"error": e.to_string()}))?
                        );
                        continue;
                    }
                };
                if req.op == "quit" || req.op == "shutdown" {
                    println!(
                        "{}",
                        serde_json::to_string(&serde_json::json!({"ok": true, "op": "shutdown"}))?
                    );
                    break;
                }
                handle_lab_json_cmd(&vms, &switch, req)?;
            } else {
                let _ = execute_lab_repl_line(&vms, &switch, trimmed, json_mode)?;
            }
        }
    }

    switch.flush_pcap();
    for (_, vm) in vms {
        vm.shutdown();
    }
    Ok(final_exit)
}

fn execute_lab_step(
    vms: &BTreeMap<String, Vm>,
    switch: &Arc<VirtualSwitch>,
    step: &str,
    json_mode: bool,
) -> Result<i32> {
    if step == "stats" || step == "topology" {
        print_lab_stats(switch, json_mode)?;
        return Ok(0);
    }
    if step == "macs" {
        print_lab_macs(switch, json_mode)?;
        return Ok(0);
    }
    if let Some(node) = step.strip_prefix("cut:") {
        let ok = switch.cut_link(node.trim());
        print_lab_action("cut", node.trim(), ok, json_mode)?;
        return Ok(if ok { 0 } else { 1 });
    }
    if let Some(node) = step.strip_prefix("reconnect:") {
        let ok = switch.reconnect_link(node.trim());
        print_lab_action("reconnect", node.trim(), ok, json_mode)?;
        return Ok(if ok { 0 } else { 1 });
    }
    if let Some(rest) = step.strip_prefix("drop:")
        && let Some((node, pct_s)) = rest.split_once(':')
    {
        let pct: u8 = pct_s.trim().parse().unwrap_or(0);
        let ok = switch.set_drop_rate(node.trim(), pct);
        print_lab_action("drop", node.trim(), ok, json_mode)?;
        return Ok(if ok { 0 } else { 1 });
    }
    if let Some(rest) = step.strip_prefix("delay:")
        && let Some((node, ms_s)) = rest.split_once(':')
    {
        let ms: u64 = ms_s.trim().parse().unwrap_or(0);
        let ok = switch.set_delay_ms(node.trim(), ms);
        print_lab_action("delay", node.trim(), ok, json_mode)?;
        return Ok(if ok { 0 } else { 1 });
    }
    let Some((node, cmd)) = step.split_once(':') else {
        bail!(
            "invalid --run step {step:?} (expected `node:cmd`, `cut:node`, `reconnect:node`, `drop:node:pct`, `delay:node:ms`, `stats`, or `macs`)"
        );
    };
    run_lab_exec(vms, node.trim(), cmd.trim(), None, None, json_mode)
}

fn execute_lab_repl_line(
    vms: &BTreeMap<String, Vm>,
    switch: &Arc<VirtualSwitch>,
    line: &str,
    json_mode: bool,
) -> Result<i32> {
    let mut parts = line.splitn(3, char::is_whitespace);
    let op = parts.next().unwrap_or("");
    let arg1 = parts.next().unwrap_or("").trim();
    let arg2 = parts.next().unwrap_or("").trim();
    match op {
        "exec" => {
            if arg1.is_empty() || arg2.is_empty() {
                eprintln!("usage: exec <node> <shell command>");
                return Ok(1);
            }
            run_lab_exec(vms, arg1, arg2, None, None, json_mode)
        }
        "cut" => {
            let ok = switch.cut_link(arg1);
            print_lab_action("cut", arg1, ok, json_mode)?;
            Ok(if ok { 0 } else { 1 })
        }
        "reconnect" => {
            let ok = switch.reconnect_link(arg1);
            print_lab_action("reconnect", arg1, ok, json_mode)?;
            Ok(if ok { 0 } else { 1 })
        }
        "drop" => {
            let pct: u8 = arg2.parse().unwrap_or(0);
            let ok = switch.set_drop_rate(arg1, pct);
            print_lab_action("drop", arg1, ok, json_mode)?;
            Ok(if ok { 0 } else { 1 })
        }
        "delay" => {
            let ms: u64 = arg2.parse().unwrap_or(0);
            let ok = switch.set_delay_ms(arg1, ms);
            print_lab_action("delay", arg1, ok, json_mode)?;
            Ok(if ok { 0 } else { 1 })
        }
        "stats" | "topology" | "ls" => {
            print_lab_stats(switch, json_mode)?;
            Ok(0)
        }
        "macs" => {
            print_lab_macs(switch, json_mode)?;
            Ok(0)
        }
        _ => {
            eprintln!(
                "unknown lab command {op:?} (try: exec, cut, reconnect, drop, delay, stats, macs, quit)"
            );
            Ok(1)
        }
    }
}

fn handle_lab_json_cmd(
    vms: &BTreeMap<String, Vm>,
    switch: &Arc<VirtualSwitch>,
    req: LabJsonCmd,
) -> Result<()> {
    match req.op.as_str() {
        "exec" => {
            let node = req.node.as_deref().unwrap_or("");
            let cmd = req.cmd.as_deref().unwrap_or("");
            let _ = run_lab_exec(vms, node, cmd, req.user, req.timeout_ms, true)?;
        }
        "cut" => {
            let node = req.node.as_deref().unwrap_or("");
            let ok = switch.cut_link(node);
            print_lab_action("cut", node, ok, true)?;
        }
        "reconnect" => {
            let node = req.node.as_deref().unwrap_or("");
            let ok = switch.reconnect_link(node);
            print_lab_action("reconnect", node, ok, true)?;
        }
        "drop" => {
            let node = req.node.as_deref().unwrap_or("");
            let ok = switch.set_drop_rate(node, req.pct.unwrap_or(0));
            print_lab_action("drop", node, ok, true)?;
        }
        "delay" => {
            let node = req.node.as_deref().unwrap_or("");
            let ok = switch.set_delay_ms(node, req.ms.unwrap_or(0));
            print_lab_action("delay", node, ok, true)?;
        }
        "stats" | "topology" => print_lab_stats(switch, true)?,
        "macs" => print_lab_macs(switch, true)?,
        other => {
            println!(
                "{}",
                serde_json::to_string(
                    &serde_json::json!({"error": format!("unknown op {other:?}")})
                )?
            );
        }
    }
    Ok(())
}

fn run_lab_exec(
    vms: &BTreeMap<String, Vm>,
    node: &str,
    cmd: &str,
    user: Option<String>,
    timeout_ms: Option<u64>,
    json_mode: bool,
) -> Result<i32> {
    let Some(vm) = vms.get(node) else {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string(
                    &serde_json::json!({"error": format!("unknown node {node:?}")})
                )?
            );
        } else {
            eprintln!("unknown node {node:?}");
        }
        return Ok(1);
    };
    let mut opts = ExecOptions::shell(cmd);
    opts.user = user.or_else(|| Some("root".to_string()));
    opts.timeout_ms = timeout_ms.or(Some(30_000));
    let res = vm.exec(&opts)?;
    let stdout = String::from_utf8_lossy(&res.stdout).to_string();
    let stderr = String::from_utf8_lossy(&res.stderr).to_string();
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "op": "exec",
                "node": node,
                "exit_code": res.exit_code,
                "stdout": stdout,
                "stderr": stderr,
            }))?
        );
    } else {
        if !stdout.is_empty() {
            print!("[{node}] {stdout}");
            if !stdout.ends_with('\n') {
                println!();
            }
        }
        if !stderr.is_empty() {
            eprint!("[{node} stderr] {stderr}");
            if !stderr.ends_with('\n') {
                eprintln!();
            }
        }
    }
    Ok(res.exit_code.unwrap_or(1))
}

fn print_lab_action(op: &str, node: &str, ok: bool, json_mode: bool) -> Result<()> {
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({"op": op, "node": node, "ok": ok}))?
        );
    } else if ok {
        println!("[switch0] {op} {node}: ok");
    } else {
        eprintln!("[switch0] {op} {node}: unknown node");
    }
    Ok(())
}

fn print_lab_stats(switch: &Arc<VirtualSwitch>, json_mode: bool) -> Result<()> {
    let stats = switch.port_stats();
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "op": "stats",
                "switch": switch.name(),
                "total_frames": switch.total_frames(),
                "ports": stats,
            }))?
        );
    } else {
        println!(
            "=== {} ({} frames switched) ===",
            switch.name(),
            switch.total_frames()
        );
        for s in stats {
            println!(
                "  port {}: {:<10} {:<11} mac={} link={} drop={}% delay={}ms tx={} rx={} dropped={}",
                s.port_id,
                s.node,
                s.ip,
                s.mac,
                if s.link_up { "up" } else { "cut" },
                s.drop_pct,
                s.delay_ms,
                s.tx_frames,
                s.rx_frames,
                s.dropped_frames
            );
        }
    }
    Ok(())
}

fn print_lab_macs(switch: &Arc<VirtualSwitch>, json_mode: bool) -> Result<()> {
    let macs = switch.mac_table();
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "op": "macs",
                "switch": switch.name(),
                "entries": macs,
            }))?
        );
    } else {
        println!(
            "=== {} MAC table ({} entries) ===",
            switch.name(),
            macs.len()
        );
        for m in macs {
            println!("  {} -> port {} ({})", m.mac, m.port_id, m.node);
        }
    }
    Ok(())
}

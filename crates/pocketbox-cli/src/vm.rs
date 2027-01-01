//! The VM that the options of `exec` and others ask for.

use crate::args::CommonVmArgs;
use crate::{lock, private};
use pocketbox::boxes::running::NO_NAMES;
use pocketbox::places::cache_dir;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use unkernel_rs::{
    AuditEvent, ExecOptions, MonitorConfig, MountSpec, NetConfig, Vm, VmConfig, open_audit_file,
    terminal_approval_callback,
};
use wasmtime::{Result, bail};

impl CommonVmArgs {
    /// The same number on every host, so that what one saves can be loaded on another.
    pub fn cpus(&self) -> u32 {
        let only_one = self.distro == "freebsd";
        self.cpus.unwrap_or(if only_one { 1 } else { 4 })
    }

    pub fn boot(&self) -> Result<Vm> {
        let mut cfg = self.vm_config(None, None)?;
        if !self.private.is_empty() {
            cfg.private_disk = Some(private::disk(&self.private)?);
        }
        let waits_for_names = !cfg.net.enabled && self.distro == "alpine";
        let vm = Vm::boot(cfg)?;
        if waits_for_names {
            let mut script = ExecOptions::shell(NO_NAMES);
            script.user = Some("root".into());
            vm.exec(&script)?;
        }
        if !self.private.is_empty() {
            private::mount(&vm, &self.private)?;
        }
        Ok(vm)
    }

    pub fn to_vm_config(&self) -> Result<VmConfig> {
        self.to_vm_config_with_serve_out(None, None)
    }

    pub fn to_vm_config_with_serve_out(
        &self,
        serve_out: Option<Arc<Mutex<io::Stdout>>>,
        ready_gate: Option<Arc<AtomicBool>>,
    ) -> Result<VmConfig> {
        if !self.private.is_empty() {
            bail!("--private works with exec, shell and wrap-mcp");
        }
        self.vm_config(serve_out, ready_gate)
    }

    fn vm_config(
        &self,
        serve_out: Option<Arc<Mutex<io::Stdout>>>,
        ready_gate: Option<Arc<AtomicBool>>,
    ) -> Result<VmConfig> {
        if let Some(disk) = &self.data_disk
            && !self.disk_ro
            && !self.disk_snapshot
        {
            lock::disk(disk, &format!("{} is", disk.display()))?;
        }
        let mut mounts = Vec::with_capacity(self.mounts.len());
        for spec in &self.mounts {
            mounts.push(MountSpec::parse(spec)?);
        }
        mounts.extend(self.work.clone());

        let audit_file = match &self.audit_file {
            Some(path) => Some(open_audit_file(path)?),
            None => None,
        };
        let tls_keylog_file = match &self.tls_keylog {
            Some(path) => Some(open_audit_file(path)?),
            None => None,
        };
        let vmi_tls = self.vmi_tls || tls_keylog_file.is_some();
        let any_ask = self.ask_net || self.ask_fs_write || self.ask_sensitive;

        let (audit_callback, approval_callback) = if let Some(out) = serve_out {
            let emit_all = self.audit;
            let cb = if emit_all || any_ask {
                Some(Arc::new(move |ev: AuditEvent| {
                    if let Some(gate) = &ready_gate
                        && !gate.load(Ordering::Acquire)
                    {
                        return;
                    }
                    let should_emit = emit_all
                        || matches!(
                            ev,
                            AuditEvent::ApprovalRequired { .. }
                                | AuditEvent::ApprovalResolved { .. }
                                | AuditEvent::VmPaused { .. }
                                | AuditEvent::VmResumed { .. }
                        );
                    if should_emit && let Ok(line) = serde_json::to_string(&ev) {
                        let mut guard = out.lock().unwrap();
                        let _ = writeln!(guard, "{line}");
                        let _ = guard.flush();
                    }
                }) as unkernel_rs::AuditCallback)
            } else {
                None
            };
            (cb, None)
        } else {
            let audit_cb = if self.audit {
                Some(Arc::new(|ev: AuditEvent| {
                    if let Ok(line) = serde_json::to_string(&ev) {
                        let mut err = io::stderr().lock();
                        let _ = writeln!(err, "{line}");
                        let _ = err.flush();
                    }
                }) as unkernel_rs::AuditCallback)
            } else {
                None
            };
            let approval_cb = if any_ask {
                Some(terminal_approval_callback())
            } else {
                None
            };
            (audit_cb, approval_cb)
        };

        let mut port_forwards = Vec::new();
        for spec in &self.publish {
            port_forwards.push(
                unkernel_rs::PortForward::parse(spec).map_err(|e| wasmtime::format_err!("{e}"))?,
            );
        }

        let mut secret_bindings = Vec::with_capacity(self.secrets.len());
        for spec in &self.secrets {
            secret_bindings.push(
                unkernel_rs::parse_secret_spec(spec).map_err(|e| wasmtime::format_err!("{e}"))?,
            );
        }

        let explicit_egress = self.net
            || self.sinkhole
            || !self.allow_hosts.is_empty()
            || vmi_tls
            || self.mitm_tls
            || !secret_bindings.is_empty()
            || self.ask_net;
        let has_port_forwards = !port_forwards.is_empty();
        let net_enabled = explicit_egress || has_port_forwards;
        let deny_all_egress = has_port_forwards && !explicit_egress;

        Ok(VmConfig {
            memory_mib: self.mem,
            cpus: self.cpus(),
            distro: if self.distro == "none" {
                None
            } else {
                Some(self.distro.clone())
            },
            distro_file: self.distro_file.clone(),
            image: self.image.clone(),
            bundle_file: self.bundle.clone(),
            cache_dir: Some(self.cache_dir.clone().unwrap_or_else(cache_dir)),
            unkernel_version: self.unkernel_version.clone(),
            offline: self.offline,
            rebuild_cache: self.rebuild_cache,
            no_disk_cache: self.no_disk_cache,
            jit: !self.no_jit,
            mounts,
            data_disk: self.data_disk.clone(),
            data_disk_ro: self.disk_ro,
            data_disk_snapshot: self.disk_snapshot,
            data_disk_snapshot_state: None,
            private_disk: None,
            disks: None,
            workspace_snapshots: Vec::new(),
            net: NetConfig {
                enabled: net_enabled,
                allow_lan: self.allow_lan,
                allow_hosts: self.allow_hosts.clone(),
                deny_all_egress,
                sinkhole: self.sinkhole,
                port_forwards,
                vmi_tls,
                tls_keylog_file,
                mitm_tls: self.mitm_tls || !secret_bindings.is_empty(),
                mitm_insecure_upstream: self.mitm_insecure_upstream,
                secrets: secret_bindings,
            },
            switch: None,
            net_device: None,
            monitor: MonitorConfig {
                audit_callback,
                audit_file,
                audit_enabled: self.audit,
                ask_net: self.ask_net,
                ask_fs_write: self.ask_fs_write,
                ask_sensitive_read: self.ask_sensitive,
                freeze_on_ask: self.freeze_on_ask,
                approval_callback,
            },
            vm_timeout: self.vm_timeout_ms.map(Duration::from_millis),
            time_warp: self.time_warp,
            sandbox: self.sandbox,
            require_sandbox: self.require_sandbox,
            forward_console: self.console,
            tcp_console: self.tcp_console.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::args::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn publish_without_explicit_net_keeps_egress_denied() {
        let cli = Cli::parse_from(["pocketbox", "exec", "-p", "127.0.0.1:8080:80", "--", "true"]);
        let Commands::Exec { vm, .. } = cli.command else {
            panic!("expected Exec");
        };
        let cfg = vm.to_vm_config().unwrap();
        assert!(cfg.net.enabled);
        assert!(cfg.net.deny_all_egress);
        assert_eq!(cfg.net.port_forwards.len(), 1);
    }

    #[test]
    fn publish_with_explicit_net_allows_outbound_egress() {
        let cli = Cli::parse_from([
            "pocketbox",
            "exec",
            "--net",
            "-p",
            "127.0.0.1:8080:80",
            "--",
            "true",
        ]);
        let Commands::Exec { vm, .. } = cli.command else {
            panic!("expected Exec");
        };
        let cfg = vm.to_vm_config().unwrap();
        assert!(cfg.net.enabled);
        assert!(!cfg.net.deny_all_egress);
    }
}

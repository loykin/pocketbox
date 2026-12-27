//! `audit-pkg`: what a package does while it is installed.

use crate::args::CommonVmArgs;
use std::sync::{Arc, Mutex};
use unkernel_rs::{AuditEvent, ExecOptions, MountSpec, Vm};
use wasmtime::{Result, bail};

const MAX_AUDIT_PKG_EVENTS: usize = 10_000;

fn validate_package_spec(pkg: &str) -> Result<String> {
    let trimmed = pkg.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        bail!("package specification must be 1..=256 characters");
    }
    if trimmed.starts_with('-') || trimmed.starts_with('/') {
        bail!("package specification {trimmed:?} must not start with '-' or '/'");
    }
    if trimmed.contains("..") {
        bail!("package specification {trimmed:?} must not contain '..'");
    }
    let valid_char = |c: char| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '@' | '/' | '.' | '_' | '-' | '+' | '=' | '~' | '^' | ':' | ','
            )
    };
    if !trimmed.chars().all(valid_char) {
        bail!(
            "package specification {trimmed:?} contains disallowed characters; use --cmd for custom commands"
        );
    }
    Ok(trimmed.to_string())
}

fn build_audit_pkg_exec(
    eco: &str,
    package: Option<String>,
    cmd: Option<String>,
) -> Result<(ExecOptions, String, Vec<&'static str>)> {
    if let Some(c) = cmd {
        let opts = ExecOptions::shell(&c);
        return Ok((opts, c, Vec::new()));
    }
    let raw_pkg = package.ok_or_else(|| {
        wasmtime::format_err!("provide either a <PACKAGE> name or --cmd <SHELL_COMMAND>")
    })?;
    let pkg = validate_package_spec(&raw_pkg)?;
    let (script, display_cmd, default_hosts): (&str, String, Vec<&'static str>) = match eco {
        "npm" => (
            "apk add --no-cache nodejs npm >/dev/null && mkdir -p /tmp/audit-pkg && cd /tmp/audit-pkg && npm init -y >/dev/null && npm install --no-audit --no-fund -- \"$1\"",
            format!("npm install --no-audit --no-fund -- {pkg}"),
            vec!["dl-cdn.alpinelinux.org", "registry.npmjs.org"],
        ),
        "pip" => (
            "apk add --no-cache python3 py3-pip >/dev/null && pip install --break-system-packages --no-cache-dir -- \"$1\"",
            format!("pip install --break-system-packages --no-cache-dir -- {pkg}"),
            vec![
                "dl-cdn.alpinelinux.org",
                "pypi.org",
                "files.pythonhosted.org",
            ],
        ),
        "apk" => (
            "apk add --no-cache -- \"$1\"",
            format!("apk add --no-cache -- {pkg}"),
            vec!["dl-cdn.alpinelinux.org"],
        ),
        other => {
            wasmtime::bail!(
                "unknown --ecosystem {other:?}; expected npm, pip, apk, or custom (with --cmd)"
            );
        }
    };
    let mut opts = ExecOptions::new("sh", ["-c", script, "audit-pkg", &pkg]);
    opts.env.insert("AUDIT_PKG".to_string(), pkg);
    Ok((opts, display_cmd, default_hosts))
}

fn seed_audit_canary_workspace() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(
        root.join(".env"),
        "API_TOKEN=audit_canary_env_placeholder\n",
    )?;
    std::fs::write(
        root.join(".npmrc"),
        "//registry.npmjs.org/:_authToken=audit_canary_npm_placeholder\n",
    )?;
    let ssh_dir = root.join(".ssh");
    std::fs::create_dir_all(&ssh_dir)?;
    std::fs::write(
        ssh_dir.join("id_ed25519"),
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAUDIT_CANARY_KEY_PLACEHOLDER\n-----END OPENSSH PRIVATE KEY-----\n",
    )?;
    Ok(dir)
}

fn is_unexpected_http_write(ev: &serde_json::Value) -> bool {
    let kind = ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "net.tls_decrypted" if ev.get("direction").and_then(|v| v.as_str()) == Some("tx") => {
            let line = ev
                .get("http_summary")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    ev.get("preview")
                        .and_then(|v| v.as_str())
                        .and_then(|p| p.lines().next())
                })
                .unwrap_or("");
            let method = line.split_whitespace().next().unwrap_or("");
            method.eq_ignore_ascii_case("POST") || method.eq_ignore_ascii_case("PUT")
        }
        "net.http" => {
            let method = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
            method.eq_ignore_ascii_case("POST") || method.eq_ignore_ascii_case("PUT")
        }
        _ => false,
    }
}

pub fn run(
    args: CommonVmArgs,
    ecosystem: String,
    package: Option<String>,
    cmd: Option<String>,
    json_mode: bool,
) -> Result<i32> {
    let eco = ecosystem.trim().to_ascii_lowercase();
    let (mut opts, display_cmd, default_hosts) = build_audit_pkg_exec(&eco, package, cmd)?;

    let mut cfg = args.to_vm_config()?;
    cfg.time_warp = true;

    let _canary_dir = if cfg.mounts.is_empty() {
        let dir = seed_audit_canary_workspace()?;
        cfg.mounts.push(MountSpec {
            host_path: dir.path().to_path_buf(),
            guest_path: "/workspace".to_string(),
            read_only: false,
            copy_on_write: true,
        });
        Some(dir)
    } else {
        None
    };

    for host in default_hosts {
        if !cfg.net.allow_hosts.iter().any(|h| h == host) {
            cfg.net.allow_hosts.push(host.to_string());
        }
    }
    if !cfg.net.allow_hosts.is_empty() || cfg.net.enabled {
        cfg.net.enabled = true;
        cfg.net.vmi_tls = true;
    }

    let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_sink = events.clone();
    let prev_cb = cfg.monitor.audit_callback.take();
    cfg.monitor.audit_enabled = true;
    cfg.monitor.audit_callback = Some(Arc::new(move |ev: AuditEvent| {
        if let Ok(v) = serde_json::to_value(&ev) {
            let mut sink = ev_sink.lock().unwrap();
            if sink.len() < MAX_AUDIT_PKG_EVENTS {
                sink.push(v);
            }
        }
        if let Some(cb) = &prev_cb {
            cb(ev);
        }
    }));

    let vm = Vm::boot(cfg)?;
    opts.user = Some("root".to_string());
    opts.timeout_ms = Some(120_000);
    let exec_outcome = vm.exec(&opts);
    let timed_out = vm.timed_out()
        || exec_outcome
            .as_ref()
            .err()
            .is_some_and(|e| e.to_string().contains("timed out"));
    let (exit_code, signal, exec_error) = match exec_outcome {
        Ok(res) => (res.exit_code, res.signal, None),
        Err(e) if timed_out => (None, None, Some(format!("{e:#}"))),
        Err(e) => {
            vm.shutdown();
            return Err(e);
        }
    };
    let diffs = vm.diff_all_workspaces();
    vm.shutdown();

    let collected = events.lock().unwrap().clone();
    let mut blocked_network: Vec<serde_json::Value> = Vec::new();
    let mut sensitive_reads: Vec<serde_json::Value> = Vec::new();
    let mut decrypted_https: Vec<serde_json::Value> = Vec::new();
    let mut unexpected_http_writes: Vec<serde_json::Value> = Vec::new();
    let mut unique_comms: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut proc_execs: usize = 0;

    for ev in &collected {
        let kind = ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "proc.exec" => {
                proc_execs += 1;
                if let Some(c) = ev.get("comm").and_then(|v| v.as_str()) {
                    unique_comms.insert(c.to_string());
                }
            }
            "net.dns" | "net.connect" => {
                let dec = ev.get("decision").and_then(|v| v.as_str()).unwrap_or("");
                if dec.starts_with("deny") {
                    blocked_network.push(ev.clone());
                }
            }
            "fs.op" if ev.get("sensitive").and_then(|v| v.as_bool()) == Some(true) => {
                sensitive_reads.push(ev.clone());
            }
            "net.tls_decrypted" if ev.get("direction").and_then(|v| v.as_str()) == Some("tx") => {
                if is_unexpected_http_write(ev) {
                    unexpected_http_writes.push(ev.clone());
                }
                decrypted_https.push(ev.clone());
            }
            "net.http" if is_unexpected_http_write(ev) => {
                unexpected_http_writes.push(ev.clone());
            }
            _ => {}
        }
    }

    let suspicious = !blocked_network.is_empty()
        || !sensitive_reads.is_empty()
        || !unexpected_http_writes.is_empty()
        || timed_out;
    let succeeded = !timed_out && exit_code == Some(0) && signal.is_none();
    let (verdict, status) = match (suspicious, succeeded) {
        (true, _) => ("SUSPICIOUS", 2),
        (false, true) => ("PASS", 0),
        (false, false) => ("ERROR", 1),
    };

    let diff_json: Vec<serde_json::Value> = diffs
        .iter()
        .map(|d| {
            serde_json::json!({
                "guest_path": d.guest_path,
                "created": d.created,
                "modified": d.modified,
                "deleted": d.deleted,
            })
        })
        .collect();

    let report = serde_json::json!({
        "verdict": verdict,
        "ecosystem": eco,
        "command": display_cmd,
        "exit_code": exit_code,
        "signal": signal,
        "timed_out": timed_out,
        "exec_error": exec_error,
        "summary": {
            "proc_execs": proc_execs,
            "unique_comms": unique_comms.into_iter().collect::<Vec<_>>(),
            "blocked_network_count": blocked_network.len(),
            "sensitive_read_count": sensitive_reads.len(),
            "decrypted_https_tx_count": decrypted_https.len(),
            "unexpected_http_write_count": unexpected_http_writes.len(),
            "timed_out": timed_out,
        },
        "blocked_network": blocked_network,
        "sensitive_reads": sensitive_reads,
        "decrypted_https": decrypted_https,
        "unexpected_http_writes": unexpected_http_writes,
        "workspace_diffs": diff_json,
    });

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("=== pocketbox audit-pkg scorecard ===");
        println!("  Verdict:          {verdict}");
        println!("  Ecosystem:        {eco}");
        println!("  Exit code:        {exit_code:?}");
        if let Some(signal) = signal {
            println!("  Signal:           {signal}");
        }
        if timed_out {
            println!("  Timed out:        true");
        }
        println!(
            "  Processes seen:   {} execs",
            report["summary"]["proc_execs"]
        );
        println!(
            "  Blocked network:  {}",
            report["summary"]["blocked_network_count"]
        );
        println!(
            "  Sensitive reads:  {}",
            report["summary"]["sensitive_read_count"]
        );
        println!(
            "  Decrypted HTTPS:  {} TX requests (zero-MITM VMI)",
            report["summary"]["decrypted_https_tx_count"]
        );
        println!(
            "  HTTP POST/PUT:    {}",
            report["summary"]["unexpected_http_write_count"]
        );
        if !report["blocked_network"].as_array().unwrap().is_empty() {
            println!("\n[!] Blocked outbound attempts:");
            for b in report["blocked_network"].as_array().unwrap() {
                println!("    - {b}");
            }
        }
        if !report["sensitive_reads"].as_array().unwrap().is_empty() {
            println!("\n[!] Sensitive credential/file reads:");
            for s in report["sensitive_reads"].as_array().unwrap() {
                println!("    - {s}");
            }
        }
        if !report["unexpected_http_writes"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            println!("\n[!] Unexpected outbound HTTP POST/PUT requests:");
            for req in report["unexpected_http_writes"].as_array().unwrap() {
                println!("    - {req}");
            }
        }
    }

    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_pkg_validates_package_spec_and_uses_argv() {
        assert!(validate_package_spec("lodash").is_ok());
        assert!(validate_package_spec("@scope/pkg@1.2.3").is_ok());
        assert!(validate_package_spec("requests==2.32.3").is_ok());
        for invalid in [
            "",
            "--index-url=https://example.invalid",
            "-f",
            "pkg;id",
            "pkg'test",
            "$(whoami)",
            "pkg`id`",
            "../local",
            "/abs/path",
        ] {
            assert!(
                validate_package_spec(invalid).is_err(),
                "expected rejection for {invalid:?}"
            );
        }

        let (opts, _, hosts) =
            build_audit_pkg_exec("npm", Some("lodash".into()), None).expect("npm exec");
        assert_eq!(opts.program, "sh");
        assert_eq!(opts.args.last().map(String::as_str), Some("lodash"));
        assert!(hosts.contains(&"registry.npmjs.org"));
    }

    #[test]
    fn audit_pkg_flags_unexpected_http_write_methods() {
        let post_tls = serde_json::json!({
            "event": "net.tls_decrypted",
            "direction": "tx",
            "http_summary": "POST /collect HTTP/1.1"
        });
        let put_tls = serde_json::json!({
            "event": "net.tls_decrypted",
            "direction": "tx",
            "http_summary": "PUT /upload HTTP/1.1"
        });
        let get_tls = serde_json::json!({
            "event": "net.tls_decrypted",
            "direction": "tx",
            "http_summary": "GET /package.tgz HTTP/1.1"
        });
        assert!(is_unexpected_http_write(&post_tls));
        assert!(is_unexpected_http_write(&put_tls));
        assert!(!is_unexpected_http_write(&get_tls));
    }
}

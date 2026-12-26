mod boxes;
mod embedded;
mod licenses;
mod lock;
mod pack;
mod private;

use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use unkernel_rs::cache::{
    DEFAULT_UNKERNEL_VERSION, KernelCacheMode, list_cached_distro_images,
    prepare_artifacts_for_cpus,
};
use unkernel_rs::{
    ApprovalDecision, AuditEvent, ExecOptions, MonitorConfig, MountSpec, NetConfig, RamSnapshot,
    RestoreOptions, StepMeta, SwitchAttachment, TimelineConfig, TimelineRecorder, VirtualSwitch,
    Vm, VmConfig, VmSnapshot, open_audit_file, peak_rss_mib, terminal_approval_callback,
};
use wasmtime::{Config, Engine, Result, bail};

const MAX_STDIN_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SERVE_WORKERS: usize = 32;
const MAX_SERVE_SNAPSHOTS: usize = 64;
const MAX_AUDIT_PKG_EVENTS: usize = 10_000;

enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !oversized && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&chunk[..take]);
            } else {
                oversized = true;
            }
            reader.consume(take);
            break;
        }
        let len = chunk.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(len);
    }
    if oversized {
        return Ok(BoundedLine::TooLong);
    }
    let line = String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(BoundedLine::Line(line))
}

#[derive(Parser, Debug)]
#[command(
    name = "pocketbox",
    version,
    about = "A small Linux VM that needs nothing installed, and boxes to keep one in a file",
    after_help = "A box:\n  \
        pocketbox new tools.qcow2 --allow-host alpinelinux.org\n  \
        pocketbox tools.qcow2                      a shell in it, with this folder at /work\n  \
        pocketbox tools.qcow2 sudo apk add git     a command in it; what it changes stays\n  \
        pocketbox snapshot tools.qcow2 good        keep it as it is now, in the file\n  \
        pocketbox restore tools.qcow2 good         back to that\n  \
        cp tools.qcow2 copy.qcow2                  a copy of all of it, when it is not running"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

const BACKUP_HELP: &str = "S3: keys and region are those of the AWS tools: AWS_ACCESS_KEY_ID, \
    AWS_SECRET_ACCESS_KEY, AWS_REGION, AWS_PROFILE, ~/.aws, or the role of the machine. \
    AWS_ENDPOINT_URL is for other storage with the same interface.";

fn port(text: &str) -> Result<String, String> {
    unkernel_rs::PortForward::parse(text).map(|_| text.trim().to_string())
}

#[derive(Args, Debug, Clone, Default)]
struct BoxArgs {
    /// Let it connect to this host and those under it (repeatable)
    #[arg(long = "allow-host", value_name = "HOST")]
    allow_hosts: Vec<String>,
    /// Let it connect to the whole internet
    #[arg(long)]
    net: bool,
    /// A port of this computer that leads to one in the box: 8080:80, for other computers too: 0.0.0.0:8080:80 (repeatable)
    #[arg(short = 'p', long, value_name = "PORT:PORT", value_parser = port)]
    publish: Vec<String>,
    /// Memory in MiB (48..=2048) [default: 1024]
    #[arg(long, value_parser = clap::value_parser!(u32).range(48..=2048))]
    mem: Option<u32>,
    /// Processors [default: 4]
    #[arg(long)]
    cpus: Option<u32>,
}

impl BoxArgs {
    fn is_some(&self) -> bool {
        self.net
            || !self.allow_hosts.is_empty()
            || !self.publish.is_empty()
            || self.mem.is_some()
            || self.cpus.is_some()
    }

    /// The settings with these on top.
    fn on(self, mut settings: boxes::Settings) -> boxes::Settings {
        let all = self.net.then(|| boxes::ALL_HOSTS.to_string());
        for host in self.allow_hosts.into_iter().chain(all) {
            if !settings.allow_hosts.contains(&host) {
                settings.allow_hosts.push(host);
            }
        }
        for port in self.publish {
            if !settings.publish.contains(&port) {
                settings.publish.push(port);
            }
        }
        settings.mem = self.mem.or(settings.mem);
        settings.cpus = self.cpus.or(settings.cpus);
        settings
    }
}

#[derive(Args, Debug, Clone)]
struct CommonVmArgs {
    /// Guest Linux RAM in MiB (48..=2048)
    #[arg(long, default_value_t = 128)]
    mem: u32,

    /// Guest virtual CPUs (1..=16) [default: 4]
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(unkernel_rs::host::MAX_VCPUS)))]
    cpus: Option<u32>,

    /// Distro image name to boot (e.g. "alpine", "debian", or "none")
    #[arg(long, default_value = "alpine")]
    distro: String,

    /// Explicit path to a local .erofs/.ext4 distro image
    #[arg(long)]
    distro_file: Option<PathBuf>,

    /// Pull & run an OCI/Docker image (e.g. alpine:3.21, python:3.13-alpine) over HTTPS without Docker
    #[arg(long)]
    image: Option<String>,

    /// Explicit path to a local unkernel.wasm bundle
    #[arg(long)]
    bundle: Option<PathBuf>,

    /// Override the pocketbox artifact cache directory
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Upstream unkernel release version to fetch/verify
    #[arg(long, default_value = DEFAULT_UNKERNEL_VERSION)]
    unkernel_version: String,

    /// Never access the network; fail if artifacts are not already cached
    #[arg(long)]
    offline: bool,

    /// Force recompilation of the guest kernel
    #[arg(long)]
    rebuild_cache: bool,

    /// Compile the kernel from Wasm without reading or writing compiled code on disk
    #[arg(long)]
    no_disk_cache: bool,

    /// Disable Cranelift guest aarch64 JIT (run kwemu interpreter-only)
    #[arg(long)]
    no_jit: bool,

    /// Mount host directory inside guest via 9P2000.L: HOST_DIR:GUEST_PATH[:ro|rw|cow]
    #[arg(short = 'm', long = "mount")]
    mounts: Vec<String>,

    /// The folder of a box, whose name can have what separates the parts of --mount.
    #[arg(skip)]
    work: Option<MountSpec>,

    /// Keep this folder of the guest with this user on this computer, apart from --disk: for logins (repeatable)
    #[arg(long, value_name = "GUEST_PATH")]
    private: Vec<String>,

    /// Attach a persistent ext4 data/overlay disk (/dev/wdb; auto-created sparse 4 GiB if missing)
    #[arg(long = "disk", alias = "data")]
    data_disk: Option<PathBuf>,

    /// Attach --disk read-only
    #[arg(long)]
    disk_ro: bool,

    /// Keep writes to --disk in an in-memory COW overlay (never modifies the host image)
    #[arg(long)]
    disk_snapshot: bool,

    /// Enable opt-in user-space outbound networking (DHCP + DNS + TCP NAT; LAN/loopback blocked by default)
    #[arg(long)]
    net: bool,

    /// Restrict outbound DNS & TCP to allowed domain/subdomain(s) (repeatable; implies --net)
    #[arg(long = "allow-host")]
    allow_hosts: Vec<String>,

    /// Allow outbound connections to private/LAN/loopback IPv4 ranges when --net is enabled
    #[arg(long)]
    allow_lan: bool,

    /// Forward host TCP port into guest ([HOST_IP:]HOST_PORT:GUEST_PORT, defaults to 127.0.0.1; keeps outbound egress blocked unless --net is also set)
    #[arg(short = 'p', long = "publish")]
    publish: Vec<String>,

    /// Method 1: Zero-touch VMI SharedMemory TLS key extraction & HTTPS plaintext auditing (implies --net)
    #[arg(long)]
    vmi_tls: bool,

    /// Append Wireshark SSLKEYLOGFILE entries extracted via --vmi-tls to a host file (pre-opened before Landlock)
    #[arg(long)]
    tls_keylog: Option<PathBuf>,

    /// Method 2: Transparent host TLS MITM proxy with an ephemeral per-VM lab Root CA (implies --net)
    #[arg(long)]
    mitm_tls: bool,

    /// Skip upstream server certificate verification in `--mitm-tls` mode (for self-signed local lab servers)
    #[arg(long)]
    mitm_insecure_upstream: bool,

    /// Host-side secret placeholder injection (`[NAME=]ENV_VAR@host[,host2]`, implies --mitm-tls & --net)
    #[arg(long = "secret")]
    secrets: Vec<String>,

    /// Zero-egress fake-internet 200-OK sinkhole: resolve all DNS locally and answer HTTP/HTTPS with 200 OK while auditing payloads
    #[arg(long)]
    sinkhole: bool,

    /// Hard VM wall-clock timeout in milliseconds (enforced via Wasmtime epoch interruption)
    #[arg(long)]
    vm_timeout_ms: Option<u64>,

    /// Fast-forward idle guest clock sleeps (sleep()/nanosleep()) to defeat malware time-bombs
    #[arg(long)]
    time_warp: bool,

    /// Enable outer Linux Landlock + PR_SET_NO_NEW_PRIVS self-sandboxing
    #[arg(long)]
    sandbox: bool,

    /// Require Landlock sandboxing (fail closed if kernel lacks support)
    #[arg(long)]
    require_sandbox: bool,

    /// Forward raw Linux kernel dmesg/console output to host stderr
    #[arg(long)]
    console: bool,

    /// Stream structured host-side audit telemetry as JSONL (stderr in exec/shell, stdout in serve)
    #[arg(long)]
    audit: bool,

    /// Append structured host-side audit JSONL events to a file (pre-opened before Landlock)
    #[arg(long)]
    audit_file: Option<PathBuf>,

    /// Require host approval before opening outbound TCP connections (implies --net)
    #[arg(long)]
    ask_net: bool,

    /// Require host approval before mutating files on mounted 9P directories
    #[arg(long)]
    ask_fs_write: bool,

    /// Require host approval before reading sensitive credential paths (.env, .npmrc, .ssh/*, etc.) on mounted 9P dirs
    #[arg(long)]
    ask_sensitive: bool,

    /// Freeze the entire guest Linux VM (epoch interruption + paused guest clock) while awaiting approval
    #[arg(long)]
    freeze_on_ask: bool,

    /// Bind a host TCP port (e.g. 127.0.0.1:2323) forwarding raw guest console stdin/stdout
    #[arg(long)]
    tcp_console: Option<String>,

    /// Record bounded per-step live-RAM timeline checkpoints into DIR for time-travel & replay
    #[arg(long)]
    timeline: Option<PathBuf>,

    /// Maximum number of live .ukram snapshots retained in --timeline (oldest pruned first)
    #[arg(long, default_value_t = unkernel_rs::timeline::DEFAULT_MAX_STEPS)]
    timeline_max_steps: usize,

    /// Maximum disk usage (MiB) for .ukram snapshots retained in --timeline
    #[arg(long, default_value_t = 64)]
    timeline_max_mb: u64,
}

impl CommonVmArgs {
    /// The same number on every host, so that what one saves can be loaded on another.
    fn cpus(&self) -> u32 {
        let only_one = self.distro == "freebsd";
        self.cpus.unwrap_or(if only_one { 1 } else { 4 })
    }

    fn boot(&self) -> Result<Vm> {
        let mut cfg = self.vm_config(None, None)?;
        if self.private.is_empty() {
            return Vm::boot(cfg);
        }
        cfg.private_disk = Some(private::disk(&self.private)?);
        let vm = Vm::boot(cfg)?;
        private::mount(&vm, &self.private)?;
        Ok(vm)
    }

    fn to_vm_config(&self) -> Result<VmConfig> {
        self.to_vm_config_with_serve_out(None, None)
    }

    fn to_vm_config_with_serve_out(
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
            cache_dir: Some(self.cache_dir.clone().unwrap_or_else(default_cache_dir)),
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

#[derive(Subcommand, Debug)]
enum Commands {
    /// Make a box: a Linux in one file, with everything that will be done in it
    New {
        /// The file to make, NAME.qcow2
        file: PathBuf,
        #[command(flatten)]
        start: BoxArgs,
        /// How large it can get in GiB; the file only takes what is used
        #[arg(long, default_value_t = 32, value_parser = clap::value_parser!(u64).range(5..=2048))]
        size: u64,
    },

    /// Start a box: a shell in it, or a command (also without the word `open`)
    Open {
        file: PathBuf,
        /// For this run only
        #[command(flatten)]
        start: BoxArgs,
        /// Guest user name; `sudo` works too
        #[arg(short, long)]
        user: Option<String>,
        /// The folder of the host at /work, instead of the current one
        #[arg(short, long, value_name = "DIR", conflicts_with = "no_work")]
        work: Option<PathBuf>,
        /// The box can read /work, not change it
        #[arg(long)]
        read_only: bool,
        /// Without a folder of the host
        #[arg(long)]
        no_work: bool,
        /// Allow on this computer the hosts and ports a box from elsewhere wants
        #[arg(long)]
        trust: bool,
        /// Start a paused box from its disk, without what it was doing
        #[arg(long)]
        anew: bool,
        /// Give the command this variable, or that of this name here; it is not kept in the box (repeatable)
        #[arg(short, long, value_name = "NAME[=VALUE]")]
        env: Vec<String>,
        /// A file with a NAME=VALUE in each line
        #[arg(long, value_name = "FILE")]
        env_file: Option<PathBuf>,
        /// Give what is piped into this to the command
        #[arg(short = 'i', long)]
        stdin: bool,
        /// Program and arguments, instead of a shell
        #[arg(trailing_var_arg = true)]
        cmd: Vec<String>,
    },

    /// Say whether a box runs, and how
    Status {
        file: PathBuf,
        /// For other programs
        #[arg(long)]
        json: bool,
    },

    /// Ask the command of a box to end, and wait until the box has stopped
    Stop {
        file: PathBuf,
        /// After so many seconds the command is ended by force [default: 8]
        #[arg(short, long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(..=86400))]
        timeout: Option<u64>,
    },

    /// Stop a box in the middle of its work, and keep that in its file: programs, memory and all
    Pause { file: PathBuf },

    /// Let a paused box go on where it was, here or on another computer
    Resume {
        file: PathBuf,
        /// The folder of this computer for /work, if it had one [default: the current one]
        #[arg(short, long, value_name = "DIR")]
        work: Option<PathBuf>,
        /// The box may only read the folder
        #[arg(long)]
        read_only: bool,
        /// Allow it the hosts and ports it had without asking
        #[arg(long)]
        trust: bool,
        /// Give what is piped into this to its command
        #[arg(short = 'i', long)]
        stdin: bool,
    },

    /// Keep a box as it is now under a name, inside its file, or list what was kept
    Snapshot {
        file: PathBuf,
        /// Without a name, those there are are listed
        name: Option<String>,
        /// Delete the one with this name; the box stays as it is
        #[arg(long, requires = "name")]
        delete: bool,
        /// List them for other programs
        #[arg(long, conflicts_with = "name")]
        json: bool,
    },

    /// Make a box what it was at a snapshot; `before-restore` brings back what it is now
    Restore { file: PathBuf, name: String },

    /// Copy a box to a folder or to S3, with the time in its name, or list what is there
    #[command(after_help = BACKUP_HELP)]
    Backup {
        /// The box; or, to list its backups, PLACE/NAME
        file: String,
        /// A folder or s3://BUCKET/PATH; there it gets a folder with the name of the box
        place: Option<String>,
        /// Delete the older backups of this box there, all but so many
        #[arg(long, value_name = "COUNT", requires = "place", value_parser = clap::value_parser!(u32).range(1..))]
        keep: Option<u32>,
        /// Answer for other programs
        #[arg(long)]
        json: bool,
    },

    /// Get a box back from its backups: the newest one, or the one named
    #[command(after_help = BACKUP_HELP)]
    Fetch {
        /// PLACE/NAME, or a line of `pocketbox backup PLACE/NAME`
        from: String,
        /// The file to make [default: NAME.qcow2]
        file: Option<PathBuf>,
    },

    /// Show how a box starts, or change it
    Set {
        file: PathBuf,
        #[command(flatten)]
        start: BoxArgs,
        /// Forget the hosts allowed before
        #[arg(long)]
        no_hosts: bool,
        /// Forget the ports published before
        #[arg(long)]
        no_ports: bool,
        /// Allow on this computer the hosts and ports a box from elsewhere wants
        #[arg(long)]
        trust: bool,
    },

    /// Write the files a self-contained build includes (see scripts/pack.sh)
    #[command(hide = true)]
    EmbedFiles {
        #[command(flatten)]
        vm: CommonVmArgs,
        dir: PathBuf,
    },

    /// Download and verify the kernel and distro image, then export compiled code
    #[command(hide = true)]
    FetchGuest {
        #[command(flatten)]
        vm: CommonVmArgs,
    },

    /// Print the licences of everything in this executable, and where its source is
    Licenses,

    /// List locally cached distro images
    #[command(hide = true)]
    Images {
        /// Override the pocketbox artifact cache directory
        #[arg(long)]
        cache_dir: Option<PathBuf>,
    },

    /// Make an executable like this one, with tools and files in its Linux
    ///
    /// The result needs nothing else to run. With arguments after `--` it runs as if it were
    /// given these first, `{dir}` being the directory it is in; `--pocketbox` as its first
    /// argument leaves them out.
    #[command(
        after_help = "Example:\n  pocketbox pack -o devbox --mem 1024 \\\n    \
        --allow-host alpinelinux.org --run 'apk add git python3' \\\n    \
        --add ./agent:/usr/local/bin/agent -- exec -m .:/work -w /work -- agent"
    )]
    Pack {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Add a file or directory of the host: HOST_PATH:/GUEST_PATH (repeatable)
        #[arg(long)]
        add: Vec<String>,

        /// Run a shell command as root in the guest and keep what it changes (repeatable)
        #[arg(long)]
        run: Vec<String>,

        /// The executable to write
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,

        /// Read what to make from a file; without -o, it is ./pocketbox.toml
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,

        /// Start from the Linux of this executable, made by `pack`
        #[arg(long)]
        from: Option<PathBuf>,

        /// Run the commands again instead of using what they led to before
        #[arg(long)]
        refresh: bool,

        /// Put it into this pocketbox executable, made for another system, instead of this one
        #[arg(long)]
        into: Option<PathBuf>,

        /// Identity to sign an executable for macOS with
        #[arg(long, default_value = "-")]
        sign: String,

        /// Timeout of each command in milliseconds
        #[arg(long, default_value_t = 1_800_000)]
        timeout_ms: u64,

        /// Arguments the executable starts with (pass after `--`)
        #[arg(last = true)]
        args: Vec<String>,
    },

    /// Boot a disposable Linux VM, execute a command, and exit with its status code
    Exec {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Guest user name or UID (default: "user"; use "root" for isolated fake-root)
        #[arg(short = 'u', long)]
        user: Option<String>,

        /// Guest working directory
        #[arg(short = 'w', long)]
        cwd: Option<String>,

        /// Environment variable KEY=VAL (repeatable)
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,

        /// Per-command timeout in milliseconds
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,

        /// Pipe host stdin into the guest command
        #[arg(long)]
        stdin: bool,

        /// Emit structured JSON result to stdout instead of raw command output
        #[arg(long)]
        json: bool,

        /// Print pending created/modified/deleted file diffs for `:cow` mounts after command exit
        #[arg(long)]
        show_diff: bool,

        /// Commit `:cow` workspace changes back to the host directory if the command exits 0
        #[arg(long)]
        commit_cow: bool,

        /// Program and arguments to run inside Linux (pass after `--`)
        #[arg(required = true, trailing_var_arg = true)]
        cmd: Vec<String>,
    },

    /// Boot Linux and attach a shell, or another program, to the terminal
    Shell {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Guest user name or UID (default: "user")
        #[arg(short = 'u', long)]
        user: Option<String>,

        /// Guest working directory
        #[arg(short = 'w', long)]
        cwd: Option<String>,

        /// Program and arguments to run instead of a shell (pass after `--`)
        #[arg(last = true)]
        cmd: Vec<String>,
    },

    /// Start a long-lived NDJSON stdin/stdout sandbox daemon for external AI agents
    #[command(hide = true)]
    Serve {
        #[command(flatten)]
        vm: CommonVmArgs,
    },

    /// Start a Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio
    #[command(hide = true)]
    Mcp {
        #[command(flatten)]
        vm: CommonVmArgs,
        /// Directory for MCP snapshot filenames (defaults to snapshots under the cache directory)
        #[arg(long)]
        snapshot_dir: Option<PathBuf>,
    },

    /// Sandbox any third-party stdio MCP server (npx/uvx/python/node) inside an isolated VM
    #[command(hide = true)]
    WrapMcp {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Optional setup shell command run as root before launching the MCP server (stderr only)
        #[arg(long)]
        setup: Option<String>,

        /// Guest user to run the MCP server as
        #[arg(short = 'u', long)]
        user: Option<String>,

        /// Guest working directory
        #[arg(short = 'w', long)]
        cwd: Option<String>,

        /// Environment variable KEY=VALUE (repeatable)
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,

        /// MCP server command and arguments (after --)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Detonate and audit a package install or script inside a disposable VM with VMI + zero-MITM TLS
    #[command(hide = true)]
    AuditPkg {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Package ecosystem preset: npm, pip, apk, or custom (use with --cmd)
        #[arg(long, default_value = "custom")]
        ecosystem: String,

        /// Package name/spec to install when using --ecosystem npm|pip|apk
        package: Option<String>,

        /// Custom shell command to detonate inside the sandbox (overrides ecosystem default)
        #[arg(long)]
        cmd: Option<String>,

        /// Emit a JSON scorecard (exit 2 for suspicious findings, 1 for a failed command, 0 on success)
        #[arg(long)]
        json: bool,
    },

    /// Run reproducible startup, exec latency, peak RSS, and JIT-on vs JIT-off CPU benchmarks
    #[command(hide = true)]
    Bench {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Emit benchmark results as JSON
        #[arg(long)]
        json: bool,
    },

    /// Boot a multi-VM Linux network lab connected over an in-process virtual Layer-2 Ethernet switch
    #[command(hide = true)]
    Lab {
        #[command(flatten)]
        vm: CommonVmArgs,

        /// Number of nodes to boot (node1..nodeN) when --node is not specified
        #[arg(long, default_value_t = 2)]
        nodes: usize,

        /// Custom node name(s) to boot on switch0 (repeatable, e.g. --node web --node client)
        #[arg(long = "node")]
        node_names: Vec<String>,

        /// Write every L2 Ethernet frame traversing switch0 to a Wireshark-compatible PCAPng file
        #[arg(long)]
        pcap: Option<PathBuf>,

        /// Run scripted lab actions and exit (repeatable): `node:cmd`, `cut:node`, `reconnect:node`, `drop:node:pct`, `delay:node:ms`, `stats`, `macs`
        #[arg(long = "run")]
        run_steps: Vec<String>,

        /// Emit structured JSON output for lab status and commands
        #[arg(long)]
        json: bool,
    },

    /// Inspect, fork, or prune recorded live-RAM timelines (--timeline)
    #[command(hide = true)]
    Replay {
        /// Timeline directory containing timeline.jsonl and step-*.ukram files
        dir: PathBuf,

        #[command(subcommand)]
        action: ReplayAction,
    },
}

#[derive(Subcommand, Debug)]
enum ReplayAction {
    /// List recorded timeline steps and current disk usage vs budget
    List,

    /// Show full forensic metadata for a single step
    Inspect {
        /// Step index to inspect
        step: u64,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },

    /// Restore a saved step's live RAM snapshot and run a command or interactive shell
    Fork {
        /// Step index to restore
        step: u64,

        #[command(flatten)]
        vm: Box<CommonVmArgs>,

        /// Optional command to run (omit for interactive PTY shell)
        #[arg(last = true)]
        cmd: Vec<String>,
    },

    /// Prune saved .ukram blobs while preserving lightweight timeline.jsonl metadata
    Prune {
        /// Number of newest live .ukram blobs to keep
        #[arg(long, default_value_t = 0)]
        keep: usize,
    },

    /// Diff two saved .ukram live-RAM snapshots offline (4 KiB pages, processes, artifacts)
    DiffRam {
        /// Baseline step index
        step_a: u64,

        /// Target step index
        step_b: u64,

        /// Emit structured JSON output
        #[arg(long)]
        json: bool,
    },
}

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

/// Where downloads go: `$POCKETBOX_CACHE_DIR`, else `pocketbox` in the user's cache directory.
fn default_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("POCKETBOX_CACHE_DIR").filter(|d| !d.is_empty()) {
        return dir.into();
    }
    unkernel_rs::default_cache_dir()
        .iter()
        .map(|part| match part.to_str() {
            Some("unkernel-rs") => "pocketbox".as_ref(),
            _ => part,
        })
        .collect()
}

/// Whether the exit status is that of a command in the guest, so that our own errors need others.
static RUNS_COMMAND: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            let text = format!("{e:#}");
            eprintln!("pocketbox error: {text}");
            ExitCode::from(if RUNS_COMMAND.load(Ordering::Relaxed) {
                boxes::session::code_of(&text)
            } else {
                1
            })
        }
    }
}

fn run() -> Result<i32> {
    pocketbox_cpu::prefer();
    embedded::install();
    let mut args = pack::install(std::env::args_os().collect())?;
    let runs = |args: &[std::ffi::OsString]| {
        let runs =
            |arg: &std::ffi::OsString| ["open", "resume", "exec", "shell"].iter().any(|c| arg == c);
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
        if named || boxes::is_one(&file) {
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
        Commands::New { file, start, size } => {
            let vm = vm_args_of(&[])?;
            let settings = start.on(boxes::Settings::default());
            boxes::create(&file, size << 30, &settings, &vm.to_vm_config()?)?;
            let bytes = std::fs::metadata(&file)?.len();
            println!("{}: {} MB", file.display(), bytes.div_ceil(1_000_000));
            Ok(0)
        }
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
            boxes::session::Command {
                program: cmd,
                user,
                cwd: None,
                env: guest_env(&env, env_file.as_deref())?,
                terminal: io::stdin().is_terminal() && io::stdout().is_terminal(),
                stdin,
            },
        ),
        Commands::Pause { file } => {
            let end = Instant::now() + Duration::from_secs(3);
            while !boxes::control::pause(&file)? {
                if !boxes::is_busy(&file)? {
                    bail!("{} is not running", file.display());
                }
                if Instant::now() > end {
                    bail!("{} is in use, but not by a run of yours", file.display());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(0)
        }
        Commands::Resume {
            file,
            work,
            read_only,
            trust,
            stdin,
        } => {
            if boxes::is_busy(&file)? {
                bail!("{} is running already, or in use", file.display());
            }
            if boxes::paused(&file)?.is_none() {
                bail!("{} is not paused", file.display());
            }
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
                boxes::session::Command {
                    program: vec![],
                    user: None,
                    cwd: None,
                    env: vec![],
                    terminal: io::stdin().is_terminal() && io::stdout().is_terminal(),
                    stdin,
                },
            )
        }
        Commands::Status { file, json } => {
            let info = boxes::control::status(&file)?;
            // Something else can have it: a snapshot or a backup, or another user.
            let busy = info.is_some() || boxes::is_busy(&file)?;
            let paused = if busy { None } else { boxes::paused(&file)? };
            if json {
                let state = match (&info, &paused) {
                    (Some(_), _) => "running",
                    (_, Some(_)) => "paused",
                    _ if busy => "busy",
                    _ => "stopped",
                };
                let mut said = serde_json::json!({ "state": state });
                if let (Some(info), Some(said)) = (info, said.as_object_mut()) {
                    let since = SystemTime::UNIX_EPOCH + Duration::from_secs(info.since);
                    if let serde_json::Value::Object(info) = serde_json::to_value(info)? {
                        said.extend(info);
                    }
                    said.insert("since".into(), boxes::backup::iso(since).into());
                }
                if let Some(paused) = paused {
                    let since = SystemTime::UNIX_EPOCH + Duration::from_secs(paused.since);
                    said["since"] = boxes::backup::iso(since).into();
                    said["command"] = paused.command.into();
                }
                println!("{said}");
            } else if let Some(paused) = paused {
                let since = SystemTime::UNIX_EPOCH + Duration::from_secs(paused.since);
                println!("paused    {}", ago(since));
                println!("command   {}", shown(&paused.command));
            } else if let Some(info) = info {
                let since = SystemTime::UNIX_EPOCH + Duration::from_secs(info.since);
                let list = |list: &[String]| match list {
                    [] => "none".to_string(),
                    list => list.join(", ").escape_debug().to_string(),
                };
                println!("running   started {}, process {}", ago(since), info.pid);
                println!("command   {}", shown(&info.command));
                println!(
                    "/work     {}",
                    info.work.map_or("none".into(), |w| w.display().to_string())
                );
                println!("ports     {}", list(&info.publish));
                println!("hosts     {}", list(&info.allow_hosts));
            } else {
                println!("{}", if busy { "busy" } else { "stopped" });
            }
            Ok(0)
        }
        Commands::Stop { file, timeout } => {
            let grace = timeout.map_or(boxes::session::GRACE, Duration::from_secs);
            let end = Instant::now() + Duration::from_secs(3);
            while !boxes::control::stop(&file, grace)? {
                if !boxes::is_busy(&file)? {
                    eprintln!("{} is not running", file.display());
                    break;
                }
                // It may be starting.
                if Instant::now() > end {
                    bail!("{} is in use, but not by a run of yours", file.display());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(0)
        }
        Commands::Snapshot {
            file,
            name,
            delete,
            json,
        } => {
            let open = boxes::Open::new(&file)?;
            match name {
                Some(name) if delete => open.delete_snapshot(&name)?,
                Some(name) => open.snapshot(&name)?,
                None if json => {
                    let list = open.snapshots();
                    let list = list.iter().map(|s| {
                        serde_json::json!({ "name": s.name, "made": boxes::backup::iso(s.made) })
                    });
                    println!("{}", list.collect::<serde_json::Value>());
                }
                None => {
                    for snapshot in open.snapshots() {
                        // A name from elsewhere could move the cursor.
                        let name = snapshot.name.escape_debug().to_string();
                        println!("{name:<30} {}", ago(snapshot.made));
                    }
                }
            }
            open.close()?;
            Ok(0)
        }
        Commands::Restore { file, name } => {
            let open = boxes::Open::new(&file)?;
            open.restore(&name)?;
            open.close()?;
            eprintln!(
                "What it was until now is the snapshot {}.",
                boxes::BEFORE_RESTORE
            );
            Ok(0)
        }
        Commands::Backup {
            file,
            place,
            keep,
            json,
        } => {
            let mb = |bytes: u64| bytes.div_ceil(1_000_000);
            if let Some(place) = place {
                let keep = keep.map(|count| count as usize);
                let (to, size, sent) = boxes::backup::make(file.as_ref(), &place, keep)?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "backup": to, "size": size, "sent": sent })
                    );
                } else {
                    eprintln!("{} MB, {} MB of it sent", mb(size), mb(sent));
                    println!("{to}");
                }
            } else if file.ends_with(".qcow2") {
                bail!("say where to: `pocketbox backup {file} FOLDER` or `… s3://BUCKET/PATH`");
            } else {
                let place = file.trim_end_matches('/');
                let list = boxes::backup::list(place)?;
                if json {
                    let list = list.iter().map(|b| {
                        let name = format!("{place}/{}", b.name);
                        serde_json::json!({ "backup": name, "size": b.size, "made": b.made() })
                    });
                    println!("{}", list.collect::<serde_json::Value>());
                    return Ok(0);
                }
                for backup in list {
                    println!("{place}/{}  {} MB", backup.name, mb(backup.size));
                }
            }
            Ok(0)
        }
        Commands::Fetch { from, file } => {
            println!("{}", boxes::backup::fetch(&from, file)?.display());
            Ok(0)
        }
        Commands::Set {
            file,
            start,
            no_hosts,
            no_ports,
            trust,
        } => {
            let mut open = boxes::Open::new(&file)?;
            let before = open.settings.clone();
            if no_hosts {
                open.settings.allow_hosts.clear();
            }
            if no_ports {
                open.settings.publish.clear();
            }
            let settings = start.on(open.settings.clone());
            if trust || settings != before {
                if !trust {
                    // What stays of a box from elsewhere.
                    open.check_network(&file, &open.settings)?;
                }
                open.settings = settings;
                open.save()?;
            }
            println!("{}", serde_json::to_string_pretty(&open.settings)?);
            open.close()?;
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
        } => {
            let options = pack::Options {
                from,
                cache: None,
                refresh,
                add,
                run,
                output: output.unwrap_or_default(),
                into,
                sign,
                timeout_ms,
                args,
            };
            cmd_pack(vm, file, options)
        }
        Commands::EmbedFiles { vm, dir } => {
            Vm::write_embedded_files(&vm.to_vm_config()?, &dir)?;
            Ok(0)
        }
        Commands::Licenses => {
            licenses::print(pack::is_packed()?)?;
            Ok(0)
        }
        Commands::FetchGuest { vm } => cmd_fetch(vm),
        Commands::Images { cache_dir } => cmd_images(cache_dir),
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
        } => cmd_exec(
            vm, user, cwd, env, timeout_ms, stdin, json, show_diff, commit_cow, cmd,
        ),
        Commands::Shell { vm, user, cwd, cmd } => cmd_shell(vm, user, cwd, cmd),
        Commands::Serve { vm } => cmd_serve(vm),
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
        } => cmd_wrap_mcp(vm, setup, user, cwd, env, cmd),
        Commands::AuditPkg {
            vm,
            ecosystem,
            package,
            cmd,
            json,
        } => cmd_audit_pkg(vm, ecosystem, package, cmd, json),
        Commands::Bench { vm, json } => cmd_bench(vm, json),
        Commands::Lab {
            vm,
            nodes,
            node_names,
            pcap,
            run_steps,
            json,
        } => cmd_lab(vm, nodes, node_names, pcap, run_steps, json),
        Commands::Replay { dir, action } => cmd_replay(dir, action),
    }
}

fn cmd_fetch(args: CommonVmArgs) -> Result<i32> {
    let mut wt_cfg = Config::new();
    wt_cfg.wasm_threads(true);
    wt_cfg.shared_memory(true);
    wt_cfg.wasm_simd(true);
    wt_cfg.epoch_interruption(true);
    let engine = Engine::new(&wt_cfg)?;

    let cache_root = args.cache_dir.clone().unwrap_or_else(default_cache_dir);
    let distro = if args.distro == "none" {
        None
    } else {
        Some(args.distro.as_str())
    };
    let art = prepare_artifacts_for_cpus(
        &engine,
        args.bundle.as_deref(),
        distro,
        args.distro_file.as_deref(),
        &cache_root,
        &args.unkernel_version,
        args.offline,
        true,
        KernelCacheMode::from_options(args.rebuild_cache, args.no_disk_cache),
        args.cpus(),
    )?;

    println!(
        "Ready ({}) in {} ms\n  cache_dir: {}\n  cwasm:     {}\n  distro:    {}\n  initrd:    {} KiB",
        if art.from_cwasm_cache {
            "reused compiled kernel"
        } else {
            "compiled kernel"
        },
        art.load_ms,
        art.cache_dir.display(),
        if args.no_disk_cache {
            "disabled".into()
        } else {
            art.cwasm_path.display().to_string()
        },
        art.distro_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into()),
        art.initrd.len() / 1024
    );
    Ok(0)
}

fn cmd_images(cache_dir: Option<PathBuf>) -> Result<i32> {
    let cache_root = cache_dir.unwrap_or_else(default_cache_dir);
    let images = list_cached_distro_images(&cache_root)?;
    let mut out = io::stdout().lock();
    writeln!(out, "Cache directory {}", cache_root.display())?;
    if images.is_empty() {
        writeln!(out, "No cached distro images found.")?;
        return Ok(0);
    }

    writeln!(
        out,
        "\n{:<16} {:<24} {:>10}  PATH",
        "IMAGE", "RELEASE", "SIZE (MiB)"
    )?;
    for image in images {
        let name = image.path.file_name().unwrap_or_default().to_string_lossy();
        let size_mib = image.size_bytes as f64 / 1_048_576.0;
        writeln!(
            out,
            "{name:<16} {:<24} {size_mib:>10.1}  {}",
            image.release,
            image.path.display()
        )?;
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_exec(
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

#[cfg(unix)]
struct RawModeGuard {
    fd: i32,
    orig: libc::termios,
    active: bool,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Self {
        let fd = libc::STDIN_FILENO;
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::isatty(fd) == 1 && libc::tcgetattr(fd, &mut orig) == 0 {
                let mut raw = orig;
                libc::cfmakeraw(&mut raw);
                let active = libc::tcsetattr(fd, libc::TCSANOW, &raw) == 0;
                return Self { fd, orig, active };
            }
            Self {
                fd,
                orig,
                active: false,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
        }
    }
}

#[cfg(windows)]
use windows_console::{RawModeGuard, terminal_size};

#[cfg(windows)]
mod windows_console {
    use std::io;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    const ENABLE_LINE_INPUT: u32 = 0x0002;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleMode(handle: RawHandle, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: RawHandle, mode: u32) -> i32;
        fn GetConsoleScreenBufferInfo(handle: RawHandle, info: *mut ScreenBufferInfo) -> i32;
    }

    /// CONSOLE_SCREEN_BUFFER_INFO
    #[repr(C)]
    #[derive(Default)]
    struct ScreenBufferInfo {
        size: [i16; 2],
        cursor: [i16; 2],
        attributes: u16,
        /// Left, top, right and bottom of what is seen, all inside it.
        window: [i16; 4],
        largest: [i16; 2],
    }

    pub(super) fn terminal_size() -> (u16, u16) {
        let mut info = ScreenBufferInfo::default();
        // SAFETY: it writes one of these, or fails if the output is not a console.
        let known =
            unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) } != 0;
        let [left, top, right, bottom] = info.window.map(i32::from);
        match (
            u16::try_from(right - left + 1),
            u16::try_from(bottom - top + 1),
        ) {
            (Ok(columns @ 1..), Ok(rows @ 1..)) if known => (columns, rows),
            _ => (80, 24),
        }
    }

    pub(super) struct RawModeGuard {
        input: RawHandle,
        output: RawHandle,
        input_mode: u32,
        output_mode: u32,
    }

    impl RawModeGuard {
        pub(super) fn enter() -> Option<Self> {
            let input = io::stdin().as_raw_handle();
            let output = io::stdout().as_raw_handle();
            let mut input_mode = 0;
            let mut output_mode = 0;
            // Terminal queries need console handles in both directions.
            if unsafe {
                GetConsoleMode(input, &mut input_mode) == 0
                    || GetConsoleMode(output, &mut output_mode) == 0
            } {
                return None;
            }

            // The guest PTY handles line editing, echo, and Ctrl+C.
            let raw_input = (input_mode
                & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            if unsafe { SetConsoleMode(input, raw_input) } == 0 {
                return None;
            }

            let guard = Self {
                input,
                output,
                input_mode,
                output_mode,
            };
            let vt_output =
                output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if unsafe { SetConsoleMode(output, vt_output) } == 0 {
                return None;
            }
            Some(guard)
        }
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.output, self.output_mode);
                SetConsoleMode(self.input, self.input_mode);
            }
        }
    }
}

#[cfg(unix)]
fn terminal_size() -> (u16, u16) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return (ws.ws_col, ws.ws_row);
        }
    }
    (80, 24)
}

#[cfg(not(any(unix, windows)))]
fn terminal_size() -> (u16, u16) {
    (80, 24)
}

fn cmd_wrap_mcp(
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

    let code = vm.run_stdio_pipes(&opts)?;
    vm.shutdown();
    Ok(code)
}

fn cmd_pack(
    mut vm: CommonVmArgs,
    file: Option<PathBuf>,
    mut options: pack::Options,
) -> Result<i32> {
    if !vm.private.is_empty() {
        bail!("--private is for how the executable starts: give it after `--`, or start.private");
    }
    let given = !options.output.as_os_str().is_empty();
    if file.is_some() || !given {
        let recipe = pack::Recipe::read(&file.unwrap_or_else(|| "pocketbox.toml".into()))?;
        vm.mem = recipe.build.mem.unwrap_or(vm.mem);
        vm.cpus = recipe.build.cpus.or(vm.cpus);
        vm.allow_hosts.extend(recipe.build.allow_hosts);
        // What the command line has goes on top of the recipe.
        options.run.splice(0..0, recipe.run);
        options.add.splice(0..0, recipe.add);
        options.from = options.from.or(recipe.from);
        if !given {
            options.output = recipe.output;
        }
        if let Some(start) = recipe.start
            && options.args.is_empty()
        {
            options.args = start.args();
        }
    }
    if options.into.is_none() && cfg!(windows) && options.output.extension().is_none() {
        options.output.set_extension("exe");
    }
    let cache = vm.cache_dir.clone().unwrap_or_else(default_cache_dir);
    options.cache = Some(cache.join("packs"));
    pack::run(vm.to_vm_config()?, options)
}

/// The variables for the guest: NAME=VALUE, or NAME for the one we have, which others cannot see
/// in the list of processes.
fn guest_env(list: &[String], file: Option<&std::path::Path>) -> Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    if let Some(file) = file {
        let text = std::fs::read_to_string(file)
            .map_err(|e| wasmtime::format_err!("{}: {e}", file.display()))?;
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
struct Start {
    start: BoxArgs,
    work: Option<PathBuf>,
    read_only: bool,
    no_work: bool,
    trust: bool,
    anew: bool,
}

fn cmd_open(
    file: &std::path::Path,
    start: Start,
    mut command: boxes::session::Command,
) -> Result<i32> {
    use boxes::{control, session};
    let check_terminal = |command: &session::Command| {
        if command.program.is_empty() && !command.terminal {
            bail!("a shell needs a terminal; give a command to run");
        }
        Ok(())
    };
    // What happens until the command is there is not forgotten.
    let (sender, events) = session::events(terminal_size);
    let end = Instant::now() + Duration::from_secs(3);
    let open = loop {
        match boxes::Open::new(file) {
            Ok(open) => break open,
            Err(e) if e.downcast_ref::<boxes::Busy>().is_some() => {
                if let Some((stream, info)) = control::session(file)? {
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
                    if let Some(work) = info.work.filter(|_| !start.no_work) {
                        if std::env::current_dir().ok().as_ref() != Some(&work) {
                            eprintln!("It is running already, with {} at /work.", work.display());
                        }
                        command.cwd = Some("/work".into());
                    }
                    check_terminal(&command)?;
                    let _raw = command.terminal.then(RawModeGuard::enter);
                    let line = Arc::new(session::Line::new(stream, Default::default()));
                    session::start(&line, &command, terminal_size)?;
                    return session::run(line, &command, events, terminal_size);
                }
                // It may be about to start, or to end.
                if Instant::now() > end {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    };
    let paused = open.memory.info()?;
    let paused = if start.anew { None } else { paused };
    if let Some(info) = &paused {
        info.check().map_err(|e| {
            let file = file.display();
            wasmtime::format_err!(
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
            let dir = boxes::work_folder()?;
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
    open.check_network(file, wanted)?;
    let mut vm = vm_args_of(&settings.args())?;
    if let Some(dir) = &work {
        command.cwd = Some("/work".into());
        vm.work = Some(MountSpec {
            host_path: dir.clone(),
            guest_path: "/work".into(),
            read_only: start.read_only,
            copy_on_write: false,
        });
    }
    let (vm, line) = if paused.is_some() {
        let (rest, snapshot) = open.memory.read(&vm.to_vm_config()?)?;
        let vm = snapshot.restore_with_options(RestoreOptions::new())?;
        let Some(stream) = vm.take_kept() else {
            bail!("its memory is damaged: there is no command");
        };
        // The guest's clock stood still.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let now = format!("@{}", now.unwrap_or_default().as_secs());
        let mut clock = ExecOptions::new("date", ["-s", &now]);
        clock.user = Some("root".into());
        vm.exec(&clock)?;
        (Arc::new(vm), Arc::new(session::Line::new(stream, rest)))
    } else {
        let vm = Arc::new(vm.boot()?);
        let line = session::Line::new(control::connect(&vm)?, Default::default());
        (vm, Arc::new(line))
    };
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let since = since.unwrap_or_default().as_secs();
    let info = control::Info {
        pid: std::process::id(),
        since,
        command: command.program.clone(),
        work: work.clone(),
        allow_hosts: settings.allow_hosts.clone(),
        publish: settings.publish.clone(),
    };
    let open = Arc::new(open);
    let pause = {
        let info = boxes::paused::Info {
            version: boxes::paused::Info::version(),
            engine: pocketbox_cpu::enabled(),
            since,
            command: command.program.clone(),
            terminal: command.terminal,
            work: work.is_some(),
            mem: settings.mem,
            cpus: settings.cpus,
            allow_hosts: settings.allow_hosts.clone(),
            publish: settings.publish.clone(),
        };
        let (vm, line, open, one) = (vm.clone(), line.clone(), open.clone(), Mutex::new(()));
        move || {
            let _one = one.lock().unwrap();
            pause_box(&vm, &line, &open, info.clone(), &settings)
        }
    };
    let host = control::Host::new(file, vm.clone(), info, sender, Arc::new(pause))?;
    let host = Arc::new(host);
    let over = Arc::new(AtomicBool::new(false));
    let (to_command, command_events) = std::sync::mpsc::channel();
    {
        let (host, over) = (host.clone(), over.clone());
        std::thread::spawn(move || {
            for event in events {
                // Ctrl+C is for our command, while there is one.
                if let session::Event::Stop(signal, grace) = &event
                    && (*signal != "INT" || over.load(Ordering::SeqCst))
                {
                    host.stop(*grace);
                }
                let _ = to_command.send(event);
            }
        });
    }
    let resumed = paused.is_some();
    let result = (|| {
        let _raw = command.terminal.then(RawModeGuard::enter);
        if resumed {
            session::go_on(&line, &command, terminal_size);
        } else {
            session::start(&line, &command, terminal_size)?;
        }
        // It runs: nobody can want to go back to then.
        open.memory.free()?;
        session::run(line.clone(), &command, command_events, terminal_size)
    })();
    over.store(true, Ordering::SeqCst);
    let result = if line.has_left() {
        // A program for a terminal leaves the cursor anywhere.
        let line = if command.terminal { "\n" } else { "" };
        eprintln!(
            "{line}Paused; `pocketbox resume {}` lets it go on.",
            file.display()
        );
        Ok(PAUSED)
    } else {
        host.close();
        result
    };
    vm.shutdown();
    open.close()?;
    host.forget();
    result
}

/// The exit status of a run that was paused: as if a signal had stopped it (SIGSTOP).
const PAUSED: i32 = 128 + 19;

/// Keeps the box as it is now in its file, and ends the VM. If that fails, the box goes on.
fn pause_box(
    vm: &Vm,
    line: &boxes::session::Line<unkernel_rs::VsockStream>,
    open: &boxes::Open,
    mut info: boxes::paused::Info,
    settings: &boxes::Settings,
) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(5);
    while !line.is_running() {
        if Instant::now() > end {
            bail!("it has no command that could go on");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // If it never goes on, this is what is left.
    let mut sync = ExecOptions::new("sync", Vec::<String>::new());
    sync.user = Some("root".into());
    vm.exec(&sync)?;
    // It may go on with what it was given for one run.
    open.trust(settings)?;
    loop {
        let mut frozen = vm.freeze()?;
        let kept = line.hold().and_then(|rest| {
            frozen.keep(&line.stream)?;
            Ok(rest)
        });
        let rest = match kept {
            Ok(rest) => rest,
            Err(e) => {
                line.release();
                drop(frozen);
                // A moment later it may be done with what it is at.
                if Instant::now() > end {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        info.since = now.unwrap_or_default().as_secs();
        let written = open.memory.write(&info, &rest, &frozen.snapshot);
        if written.is_ok() {
            line.leave();
            frozen.stop();
        } else {
            line.release();
        }
        return written;
    }
}

/// A command for the terminal, which it must not control.
fn shown(command: &[String]) -> String {
    match &command.join(" ")[..] {
        "" => "a shell".into(),
        command => command.escape_debug().to_string(),
    }
}

/// How long ago that was, in the largest unit that fits.
fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().map_or(0, |t| t.as_secs());
    for (unit, name) in [(86400, "day"), (3600, "hour"), (60, "minute")] {
        let count = seconds / unit;
        if count > 0 {
            return format!("{count} {name}{} ago", if count == 1 { "" } else { "s" });
        }
    }
    "just now".into()
}

/// These options as `exec` would understand them.
fn vm_args_of(args: &[String]) -> Result<CommonVmArgs> {
    #[derive(Parser)]
    struct Only {
        #[command(flatten)]
        vm: CommonVmArgs,
    }
    let args = std::iter::once("pocketbox").chain(args.iter().map(String::as_str));
    Ok(Only::try_parse_from(args)?.vm)
}

fn cmd_shell(
    vm_args: CommonVmArgs,
    user: Option<String>,
    cwd: Option<String>,
    cmd: Vec<String>,
) -> Result<i32> {
    let vm = vm_args.boot()?;
    let (cols, rows) = terminal_size();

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

fn write_json_line(out: &Arc<Mutex<io::Stdout>>, value: &impl Serialize) -> Result<()> {
    let line = serde_json::to_string(value)?;
    let mut guard = out.lock().unwrap();
    writeln!(guard, "{line}")?;
    guard.flush()?;
    Ok(())
}

fn cmd_serve(vm_args: CommonVmArgs) -> Result<i32> {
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

fn cmd_bench(vm_args: CommonVmArgs, json: bool) -> Result<i32> {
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

fn cmd_lab(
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

fn cmd_audit_pkg(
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

fn cmd_replay(dir: PathBuf, action: ReplayAction) -> Result<i32> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn bounded_line_enforces_limit_and_recovers() {
        let input = b"01234567890123456789\n{\"shutdown\":true}\n";
        let mut reader = io::BufReader::new(&input[..]);
        assert!(matches!(
            read_bounded_line(&mut reader, 18).unwrap(),
            BoundedLine::TooLong
        ));
        match read_bounded_line(&mut reader, 32).unwrap() {
            BoundedLine::Line(l) => assert_eq!(l.trim(), "{\"shutdown\":true}"),
            _ => panic!("expected subsequent line"),
        }
    }

    #[test]
    fn parses_replay_diff_ram_and_serve_timeline_flags() {
        let cli = Cli::parse_from([
            "pocketbox",
            "replay",
            "/tmp/tl",
            "diff-ram",
            "0",
            "1",
            "--json",
        ]);
        match cli.command {
            Commands::Replay {
                dir,
                action:
                    ReplayAction::DiffRam {
                        step_a,
                        step_b,
                        json,
                    },
            } => {
                assert_eq!(dir, PathBuf::from("/tmp/tl"));
                assert_eq!((step_a, step_b, json), (0, 1, true));
            }
            _ => panic!("expected Replay DiffRam"),
        }

        let cli2 = Cli::parse_from([
            "pocketbox",
            "serve",
            "--timeline",
            "/tmp/tl",
            "--timeline-max-steps",
            "5",
            "--timeline-max-mb",
            "32",
        ]);
        match cli2.command {
            Commands::Serve { vm } => {
                assert_eq!(vm.timeline, Some(PathBuf::from("/tmp/tl")));
                assert_eq!(vm.timeline_max_steps, 5);
                assert_eq!(vm.timeline_max_mb, 32);
            }
            _ => panic!("expected Serve"),
        }
    }
}

//! The command line. What there is to know about each option is in its help.

use clap::{Args, Parser, Subcommand};
use pocketbox::boxes;
use std::path::PathBuf;
use std::sync::LazyLock;
use unkernel_rs::MountSpec;
use unkernel_rs::cache::DEFAULT_UNKERNEL_VERSION;

#[derive(Parser, Debug)]
#[command(
    name = "pocketbox",
    version,
    long_version = &**LONG_VERSION,
    about = "A small Linux VM that needs nothing installed, and boxes to keep one in a file",
    after_help = "A box:\n  \
        pocketbox new tools.qcow2 --allow-host alpinelinux.org\n  \
        pocketbox tools.qcow2                      a shell in it, with this folder at /work\n  \
        pocketbox tools.qcow2 sudo apk add git     a command in it; what it changes stays\n  \
        pocketbox snapshot tools.qcow2 good        keep it as it is now, in the file\n  \
        pocketbox restore tools.qcow2 good         back to that\n  \
        cp tools.qcow2 copy.qcow2                  a copy of all of it, when it is not running"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// With what it is made of, to say where something that is wrong came in.
static LONG_VERSION: LazyLock<String> = LazyLock::new(|| {
    let guest = pocketbox::GUEST;
    format!(
        "{}\ncore {}\nguest {} (Linux {}, Alpine {})",
        pocketbox::VERSION,
        pocketbox::CORE_ID,
        guest.release,
        guest.linux,
        guest.alpine
    )
});

const BACKUP_HELP: &str = "S3: keys and region are those of the AWS tools: AWS_ACCESS_KEY_ID, \
    AWS_SECRET_ACCESS_KEY, AWS_REGION, AWS_PROFILE, ~/.aws, or the role of the machine. \
    AWS_ENDPOINT_URL is for other storage with the same interface.";

fn port(text: &str) -> Result<String, String> {
    unkernel_rs::PortForward::parse(text).map(|_| text.trim().to_string())
}

#[derive(Args, Debug, Clone, Default)]
pub struct BoxArgs {
    /// Let it connect to this host and those under it (repeatable)
    #[arg(long = "allow-host", value_name = "HOST")]
    pub allow_hosts: Vec<String>,
    /// Let it connect to the whole internet
    #[arg(long)]
    pub net: bool,
    /// A port of this computer that leads to one in the box: 8080:80, for other computers too: 0.0.0.0:8080:80 (repeatable)
    #[arg(short = 'p', long, value_name = "PORT:PORT", value_parser = port)]
    pub publish: Vec<String>,
    /// Memory in MiB (48..=2048) [default: 1024]
    #[arg(long, value_parser = clap::value_parser!(u32).range(48..=2048))]
    pub mem: Option<u32>,
    /// Processors [default: 4]
    #[arg(long)]
    pub cpus: Option<u32>,
}

impl BoxArgs {
    pub fn is_some(&self) -> bool {
        self.net
            || !self.allow_hosts.is_empty()
            || !self.publish.is_empty()
            || self.mem.is_some()
            || self.cpus.is_some()
    }

    /// The settings with these on top.
    pub fn on(self, mut settings: boxes::Settings) -> boxes::Settings {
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

pub const DEFAULT_MEM: u32 = 128;

#[derive(Args, Debug, Clone)]
pub struct CommonVmArgs {
    /// Guest Linux RAM in MiB (48..=2048)
    #[arg(long, default_value_t = DEFAULT_MEM)]
    pub mem: u32,

    /// Guest virtual CPUs (1..=16) [default: 4]
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(unkernel_rs::host::MAX_VCPUS)))]
    pub cpus: Option<u32>,

    /// Distro image name to boot (e.g. "alpine", "debian", or "none")
    #[arg(long, default_value = "alpine")]
    pub distro: String,

    /// Explicit path to a local .erofs/.ext4 distro image
    #[arg(long)]
    pub distro_file: Option<PathBuf>,

    /// Pull & run an OCI/Docker image (e.g. alpine:3.21, python:3.13-alpine) over HTTPS without Docker
    #[arg(long)]
    pub image: Option<String>,

    /// Explicit path to a local unkernel.wasm bundle
    #[arg(long)]
    pub bundle: Option<PathBuf>,

    /// Override the pocketbox artifact cache directory
    #[arg(long)]
    pub cache_dir: Option<PathBuf>,

    /// Upstream unkernel release version to fetch/verify
    #[arg(long, default_value = DEFAULT_UNKERNEL_VERSION)]
    pub unkernel_version: String,

    /// Never access the network; fail if artifacts are not already cached
    #[arg(long)]
    pub offline: bool,

    /// Force recompilation of the guest kernel
    #[arg(long)]
    pub rebuild_cache: bool,

    /// Compile the kernel from Wasm without reading or writing compiled code on disk
    #[arg(long)]
    pub no_disk_cache: bool,

    /// Disable Cranelift guest aarch64 JIT (run kwemu interpreter-only)
    #[arg(long)]
    pub no_jit: bool,

    /// Mount host directory inside guest via 9P2000.L: HOST_DIR:GUEST_PATH[:ro|rw|cow]
    #[arg(short = 'm', long = "mount")]
    pub mounts: Vec<String>,

    /// The folder of a box, whose name can have what separates the parts of --mount.
    #[arg(skip)]
    pub work: Option<MountSpec>,

    /// Keep this folder of the guest with this user on this computer, apart from --disk: for logins (repeatable)
    #[arg(long, value_name = "GUEST_PATH")]
    pub private: Vec<String>,

    /// Attach a persistent ext4 data/overlay disk (/dev/wdb; auto-created sparse 4 GiB if missing)
    #[arg(long = "disk", alias = "data")]
    pub data_disk: Option<PathBuf>,

    /// Attach --disk read-only
    #[arg(long)]
    pub disk_ro: bool,

    /// Keep writes to --disk in an in-memory COW overlay (never modifies the host image)
    #[arg(long)]
    pub disk_snapshot: bool,

    /// Enable opt-in user-space outbound networking (DHCP + DNS + TCP NAT; LAN/loopback blocked by default)
    #[arg(long)]
    pub net: bool,

    /// Restrict outbound DNS & TCP to allowed domain/subdomain(s) (repeatable; implies --net)
    #[arg(long = "allow-host")]
    pub allow_hosts: Vec<String>,

    /// Allow outbound connections to private/LAN/loopback IPv4 ranges when --net is enabled
    #[arg(long)]
    pub allow_lan: bool,

    /// Forward host TCP port into guest ([HOST_IP:]HOST_PORT:GUEST_PORT, defaults to 127.0.0.1; keeps outbound egress blocked unless --net is also set)
    #[arg(short = 'p', long = "publish")]
    pub publish: Vec<String>,

    /// Method 1: Zero-touch VMI SharedMemory TLS key extraction & HTTPS plaintext auditing (implies --net)
    #[arg(long)]
    pub vmi_tls: bool,

    /// Append Wireshark SSLKEYLOGFILE entries extracted via --vmi-tls to a host file (pre-opened before Landlock)
    #[arg(long)]
    pub tls_keylog: Option<PathBuf>,

    /// Method 2: Transparent host TLS MITM proxy with an ephemeral per-VM lab Root CA (implies --net)
    #[arg(long)]
    pub mitm_tls: bool,

    /// Skip upstream server certificate verification in `--mitm-tls` mode (for self-signed local lab servers)
    #[arg(long)]
    pub mitm_insecure_upstream: bool,

    /// Host-side secret placeholder injection (`[NAME=]ENV_VAR@host[,host2]`, implies --mitm-tls & --net)
    #[arg(long = "secret")]
    pub secrets: Vec<String>,

    /// Zero-egress fake-internet 200-OK sinkhole: resolve all DNS locally and answer HTTP/HTTPS with 200 OK while auditing payloads
    #[arg(long)]
    pub sinkhole: bool,

    /// Hard VM wall-clock timeout in milliseconds (enforced via Wasmtime epoch interruption). It
    /// is also how long the guest has to boot and to reach readiness, each with this whole span,
    /// so raise it where a slow host times out before the guest is up (default 30s for each)
    #[arg(long)]
    pub vm_timeout_ms: Option<u64>,

    /// Fast-forward idle guest clock sleeps (sleep()/nanosleep()) to defeat malware time-bombs
    #[arg(long)]
    pub time_warp: bool,

    /// Enable outer Linux Landlock + PR_SET_NO_NEW_PRIVS self-sandboxing
    #[arg(long)]
    pub sandbox: bool,

    /// Require Landlock sandboxing (fail closed if kernel lacks support)
    #[arg(long)]
    pub require_sandbox: bool,

    /// Forward raw Linux kernel dmesg/console output to host stderr
    #[arg(long)]
    pub console: bool,

    /// Stream structured host-side audit telemetry as JSONL (stderr in exec/shell, stdout in serve)
    #[arg(long)]
    pub audit: bool,

    /// Append structured host-side audit JSONL events to a file (pre-opened before Landlock)
    #[arg(long)]
    pub audit_file: Option<PathBuf>,

    /// Require host approval before opening outbound TCP connections (implies --net)
    #[arg(long)]
    pub ask_net: bool,

    /// Require host approval before mutating files on mounted 9P directories
    #[arg(long)]
    pub ask_fs_write: bool,

    /// Require host approval before reading sensitive credential paths (.env, .npmrc, .ssh/*, etc.) on mounted 9P dirs
    #[arg(long)]
    pub ask_sensitive: bool,

    /// Freeze the entire guest Linux VM (epoch interruption + paused guest clock) while awaiting approval
    #[arg(long)]
    pub freeze_on_ask: bool,

    /// Bind a host TCP port (e.g. 127.0.0.1:2323) forwarding raw guest console stdin/stdout
    #[arg(long)]
    pub tcp_console: Option<String>,

    /// Record bounded per-step live-RAM timeline checkpoints into DIR for time-travel & replay
    #[arg(long)]
    pub timeline: Option<PathBuf>,

    /// Maximum number of live .ukram snapshots retained in --timeline (oldest pruned first)
    #[arg(long, default_value_t = unkernel_rs::timeline::DEFAULT_MAX_STEPS)]
    pub timeline_max_steps: usize,

    /// Maximum disk usage (MiB) for .ukram snapshots retained in --timeline
    #[arg(long, default_value_t = 64)]
    pub timeline_max_mb: u64,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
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

    /// Write the Linux of this executable to a folder, for programs with the library to include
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

    /// Print the identifier of the core build shared with the SDKs
    CoreId,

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

        /// Read what to make from a file; without -o, it is ./pocketbox.toml or ./pocketbox.json
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,

        /// Start from the Linux of this executable, made by `pack`, or from a container image: debian:13-slim, or image.tar of `docker save`
        #[arg(long)]
        from: Option<PathBuf>,

        /// Print the JSON Schema of the file, with which editors know what can be in it
        #[arg(long, exclusive = true)]
        schema: bool,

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
pub enum ReplayAction {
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

#[cfg(test)]
mod tests {
    use super::*;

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

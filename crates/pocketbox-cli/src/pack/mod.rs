//! `pocketbox pack`: an executable like this one, with more in its Linux.

mod chunks;
mod erofs;
mod exe;
mod recipe;

pub use recipe::Recipe;

use crate::args::CommonVmArgs;
use erofs::{Kind, Node, Tree};
use pocketbox::places::cache_dir;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use unkernel_rs::{ExecOptions, Vm, VmConfig};
use wasmtime::{Result, bail};

/// The first argument with which a pack ignores the arguments it was made with.
const PLAIN: &str = "--pocketbox";

/// Makes VMs use the pack of this executable. Gives the arguments to go by.
pub fn install(args: Vec<OsString>) -> Result<Vec<OsString>> {
    let Some((file, pack)) = exe::own()? else {
        return Ok(args);
    };
    provide(file, &pack)?;
    let mut args = args.into_iter();
    let mut out: Vec<OsString> = args.next().into_iter().collect();
    let mut args = args.peekable();
    if args.next_if(|a| a == PLAIN).is_none() && !pack.args.is_empty() {
        let exe = std::env::current_exe()?.canonicalize()?;
        let dir = exe.parent().unwrap_or(Path::new("/")).display().to_string();
        // Windows gives such a path a prefix that not all of it takes.
        let dir = dir.strip_prefix(r"\\?\").unwrap_or(&dir);
        out.extend(pack.args.iter().map(|a| a.replace("{dir}", dir).into()));
    }
    out.extend(args);
    Ok(out)
}

/// Whether this executable has a Linux that [`run`] made.
pub fn is_packed() -> Result<bool> {
    Ok(exe::own()?.is_some())
}

fn provide(file: File, pack: &exe::Pack) -> Result<()> {
    let image = chunks::Chunks::new(file, pack.start, pack.size, pack.ends.clone())?;
    unkernel_rs::embedded::provide_root(Arc::new(image));
    Ok(())
}

pub struct Options {
    /// The executable whose Linux to start from, instead of that of this one.
    pub from: Option<PathBuf>,
    /// Keeps what `run` led to there, and takes it from there.
    pub cache: Option<PathBuf>,
    /// Runs the commands even if their result is there.
    pub refresh: bool,
    pub add: Vec<String>,
    pub run: Vec<String>,
    pub output: PathBuf,
    pub into: Option<PathBuf>,
    pub sign: String,
    pub timeout_ms: u64,
    pub args: Vec<String>,
}

/// Where the contents of a file are.
enum Content {
    Host(PathBuf),
    /// In the archive that came from the guest.
    Guest(u64),
    Made(Vec<u8>),
}

type Root = Tree<Content>;

pub fn run(cfg: VmConfig, opts: Options) -> Result<i32> {
    let mut add = Vec::new();
    for spec in &opts.add {
        // The last one, as a Windows path has a colon too.
        match spec.rsplit_once(":/") {
            Some((host, guest)) if !host.is_empty() && !guest.is_empty() => {
                let host = PathBuf::from(host);
                std::fs::symlink_metadata(&host)
                    .map_err(|e| wasmtime::format_err!("--add {}: {e}", host.display()))?;
                add.push((host, format!("/{guest}")));
            }
            _ => bail!("invalid --add {spec:?} (expected HOST_PATH:/GUEST_PATH)"),
        }
    }
    let base = exe::Base::read(&match &opts.into {
        Some(path) => path.clone(),
        None => std::env::current_exe()?,
    })?;
    if base.is_macho() && !cfg!(target_os = "macos") {
        bail!("an executable for macOS can only be made on macOS, which signs it");
    }

    let origin = match &opts.from {
        Some(path) => match exe::of(path)? {
            Some((file, pack)) => {
                provide(file, &pack)?;
                Some(pack)
            }
            None => bail!("{} has no Linux of its own to start from", path.display()),
        },
        None => exe::own()?.map(|(_, pack)| pack),
    };
    let key = cache_key(&cfg, origin.as_ref(), &opts.run);
    let mut archive = match kept(&opts, &key) {
        Some(archive) => {
            eprintln!("The result of the commands is there already (--refresh runs them again).");
            archive
        }
        None => match build(cfg, &opts, &key)? {
            Ok(archive) => archive,
            Err(code) => return Ok(code),
        },
    };

    let mut root = from_archive(&mut archive)?;
    for (host, guest) in &add {
        add_host(&mut root, host, guest.as_bytes())?;
    }
    let id = identity(&root);
    root.put(
        b"/usr/lib/kw-image",
        file(0o644, Content::Made(format!("pocketbox {id}\n").into())),
    )?;

    let dir = match opts.output.parent() {
        Some(dir) if dir != Path::new("") => dir,
        _ => Path::new("."),
    };
    let mut out = tempfile::NamedTempFile::new_in(dir)?;
    let start = base.len();
    out.as_file().set_len(start)?;
    out.seek(SeekFrom::Start(start))?;
    let mut image = chunks::Writer::new(BufWriter::new(out.as_file()));
    erofs::write(&root, "kwroot", |c| open(c, &archive), &mut image)?;
    let (size, ends) = image.finish()?;
    let pack = exe::Pack {
        id,
        args: opts.args,
        base: start,
        start,
        size,
        ends,
    };
    let macho = base.is_macho();
    base.finish(out.as_file_mut(), &pack)?;
    exe::make_executable(out.as_file())?;
    if macho {
        exe::sign(out.path(), &opts.sign)?;
    }
    let len = std::fs::metadata(out.path())?.len();
    out.persist(&opts.output)?;
    eprintln!(
        "{}: {} MB, with a Linux root of {} MB",
        opts.output.display(),
        len / 1_000_000,
        size / 1_000_000
    );
    Ok(0)
}

/// How many results of commands are kept.
const KEPT: usize = 8;

/// Names what the commands lead to: the root they start from, and they themselves.
fn cache_key(cfg: &VmConfig, origin: Option<&exe::Pack>, run: &[String]) -> String {
    let mut hash = Sha256::new();
    hash.update(env!("CARGO_PKG_VERSION"));
    hash.update(&cfg.unkernel_version);
    hash.update(format!("{:?} {:?}", cfg.distro, cfg.distro_file));
    if let Some(pack) = origin {
        hash.update(&pack.id);
        // A file may have changed while its size and time did not.
        for end in &pack.ends {
            hash.update(end.to_le_bytes());
        }
    }
    for command in run {
        hash.update((command.len() as u64).to_le_bytes());
        hash.update(command);
    }
    hex(&hash.finalize()[..16])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the same commands led to before.
fn kept(opts: &Options, key: &str) -> Option<File> {
    if opts.refresh || opts.run.is_empty() {
        return None;
    }
    let path = opts.cache.as_ref()?.join(format!("{key}.tar"));
    let file = File::open(&path).ok()?;
    // The one used longest ago goes first.
    if let Ok(file) = File::options().append(true).open(&path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    Some(file)
}

/// Runs the commands in a guest and gives an archive of its files, or a command's exit code.
fn build(cfg: VmConfig, opts: &Options, key: &str) -> Result<std::result::Result<File, i32>> {
    // What the commands took from mounted directories may be other files next time.
    let cache = opts
        .cache
        .as_ref()
        .filter(|_| !opts.run.is_empty() && cfg.mounts.is_empty());
    let vm = Vm::boot(cfg)?;
    for command in &opts.run {
        eprintln!("+ {command}");
        let code = guest(&vm, command, opts.timeout_ms, &mut io::stderr())?;
        if code != 0 {
            eprintln!("pocketbox error: {command:?} ended with {code}");
            vm.shutdown();
            return Ok(Err(code));
        }
    }
    let mut archive = match cache {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            tempfile::Builder::new().prefix("new-").tempfile_in(dir)?
        }
        None => tempfile::NamedTempFile::new()?,
    };
    let skip = SKIPPED.map(|(name, _)| name).join("|");
    let code = guest(
        &vm,
        &format!("cd / && ls -A | grep -vxE '{skip}' | tar -cf - -T -"),
        opts.timeout_ms,
        &mut archive,
    )?;
    vm.shutdown();
    if code != 0 {
        bail!("the guest could not hand over its files");
    }
    let file = archive.reopen()?;
    if let Some(dir) = cache {
        archive.persist(dir.join(format!("{key}.tar")))?;
        remove_oldest(dir)?;
    }
    Ok(Ok(file))
}

fn remove_oldest(dir: &Path) -> Result<()> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "tar") {
            all.push((std::fs::metadata(&path)?.modified()?, path));
        }
    }
    all.sort();
    for (_, path) in all.iter().rev().skip(KEPT) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// Runs a shell command as root with its output to `out`.
fn guest(vm: &Vm, command: &str, timeout_ms: u64, out: &mut dyn Write) -> Result<i32> {
    let mut exec = ExecOptions::new("/bin/sh", ["-c", command]);
    exec.user = Some("root".into());
    exec.timeout_ms = Some(timeout_ms);
    let res = vm.exec_streaming(&exec, &mut |stderr, bytes| {
        if stderr {
            io::stderr().write_all(bytes)
        } else {
            out.write_all(bytes)
        }
    })?;
    Ok(res
        .exit_code
        .unwrap_or_else(|| res.signal.map_or(1, |s| 128 + s)))
}

/// What the guest mounts something on, with the mode of the directory for it.
const SKIPPED: [(&str, u16); 7] = [
    ("data", 0o755),
    ("dev", 0o755),
    ("mnt", 0o755),
    ("proc", 0o555),
    ("run", 0o755),
    ("sys", 0o555),
    ("tmp", 0o1777),
];

fn file(mode: u16, content: Content) -> Node<Content> {
    let size = match &content {
        Content::Made(bytes) => bytes.len() as u64,
        _ => 0,
    };
    Node {
        mode: erofs::S_IFREG | mode,
        uid: 0,
        gid: 0,
        mtime: 0,
        kind: Kind::File { size, content },
    }
}

fn dir(mode: u16) -> Node<Content> {
    Node {
        mode: erofs::S_IFDIR | mode,
        kind: Kind::Dir(Default::default()),
        ..file(0, Content::Made(Vec::new()))
    }
}

fn from_archive(archive: &mut File) -> Result<Root> {
    archive.seek(SeekFrom::Start(0))?;
    let mut root = Tree::new();
    for (name, mode) in SKIPPED {
        root.put(name.as_bytes(), dir(mode))?;
    }
    for entry in tar::Archive::new(BufReader::new(archive)).entries()? {
        let entry = entry?;
        let path = entry.path_bytes().into_owned();
        let header = entry.header();
        let target = || {
            entry
                .link_name_bytes()
                .map(|t| t.into_owned())
                .ok_or_else(|| wasmtime::format_err!("a link without a target"))
        };
        use tar::EntryType as T;
        let (kind, format) = match header.entry_type() {
            T::Link => {
                let Some(target) = root.get(&target()?) else {
                    bail!("a hard link to a file that is not there");
                };
                root.hard_link(&path, target)?;
                continue;
            }
            T::Regular | T::Continuous | T::GNUSparse => (
                Kind::File {
                    size: entry.size(),
                    content: Content::Guest(entry.raw_file_position()),
                },
                erofs::S_IFREG,
            ),
            T::Symlink => (Kind::Link(target()?), erofs::S_IFLNK),
            T::Directory => (Kind::Dir(Default::default()), erofs::S_IFDIR),
            T::Fifo => (Kind::Device(0, 0), erofs::S_IFIFO),
            kind @ (T::Char | T::Block) => (
                Kind::Device(
                    header.device_major()?.unwrap_or(0),
                    header.device_minor()?.unwrap_or(0),
                ),
                if kind == T::Char {
                    erofs::S_IFCHR
                } else {
                    erofs::S_IFBLK
                },
            ),
            _ => continue,
        };
        root.put(
            &path,
            Node {
                mode: format | (header.mode()? & 0o7777) as u16,
                uid: header.uid()? as u32,
                gid: header.gid()? as u32,
                mtime: header.mtime()?,
                kind,
            },
        )?;
    }
    Ok(root)
}

/// Adds a file or a directory of the host. It belongs to the owner of the directory it goes to.
fn add_host(root: &mut Root, host: &Path, guest: &[u8]) -> Result<()> {
    // What was named itself may be a link; those below stay links.
    let meta = std::fs::metadata(host)?;
    let parent = guest.iter().rposition(|&b| b == b'/').unwrap_or(0);
    let parent = root.make_dir(&guest[..parent])?;
    let owner = (root.nodes[parent].uid, root.nodes[parent].gid);
    add_as(root, host, guest, &meta, owner)
}

fn add_as(
    root: &mut Root,
    host: &Path,
    guest: &[u8],
    meta: &std::fs::Metadata,
    (uid, gid): (u32, u32),
) -> Result<()> {
    #[cfg(unix)]
    let mode = (std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777) as u16;
    // Windows does not say what is a program.
    #[cfg(not(unix))]
    let mode = 0o755;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |t| t.as_secs());
    let (kind, format, mode) = if meta.is_dir() {
        // Everyone in the guest can use what is packed.
        (
            Kind::Dir(Default::default()),
            erofs::S_IFDIR,
            mode | (mode & 0o500) >> 3 | (mode & 0o500) >> 6,
        )
    } else if meta.is_symlink() {
        let target = std::fs::read_link(host)?;
        let Some(target) = target.to_str() else {
            bail!("{}: the link is not Unicode", host.display());
        };
        let target = if cfg!(windows) {
            target.replace('\\', "/")
        } else {
            target.into()
        };
        (Kind::Link(target.into()), erofs::S_IFLNK, 0o777)
    } else if meta.is_file() {
        let kind = Kind::File {
            size: meta.len(),
            content: Content::Host(host.to_path_buf()),
        };
        let mode = mode | (mode & 0o500) >> 3 | (mode & 0o500) >> 6;
        (kind, erofs::S_IFREG, mode)
    } else {
        bail!("{}: neither a file nor a directory", host.display());
    };
    root.put(
        guest,
        Node {
            mode: format | mode,
            uid,
            gid,
            mtime,
            kind,
        },
    )?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(host)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                bail!("{}: the name is not Unicode", entry.path().display());
            };
            let guest = [guest, b"/", name.as_bytes()].concat();
            add_as(root, &entry.path(), &guest, &entry.metadata()?, (uid, gid))?;
        }
    }
    Ok(())
}

/// Tells one root from another: the guest notes when the one below its changes is a new one.
fn identity(root: &Root) -> String {
    let mut hash = Sha256::new();
    for node in &root.nodes {
        hash.update(node.mode.to_le_bytes());
        hash.update(node.mtime.to_le_bytes());
        match &node.kind {
            Kind::Dir(entries) => {
                for (name, id) in entries {
                    hash.update(name);
                    hash.update(id.to_le_bytes());
                }
            }
            Kind::File { size, .. } => hash.update(size.to_le_bytes()),
            Kind::Link(target) => hash.update(target),
            Kind::Device(..) => {}
        }
    }
    hex(&hash.finalize()[..8])
}

fn open<'a>(content: &'a Content, archive: &'a File) -> io::Result<Box<dyn Read + 'a>> {
    Ok(match content {
        Content::Host(path) => Box::new(File::open(path)?),
        Content::Guest(at) => {
            let mut archive = archive;
            archive.seek(SeekFrom::Start(*at))?;
            Box::new(archive)
        }
        Content::Made(bytes) => Box::new(&bytes[..]),
    })
}

#[cfg(test)]
mod tests;

/// What the command line and the recipe say together.
pub fn command(mut vm: CommonVmArgs, file: Option<PathBuf>, mut options: Options) -> Result<i32> {
    if !vm.private.is_empty() {
        bail!("--private is for how the executable starts: give it after `--`, or start.private");
    }
    let given = !options.output.as_os_str().is_empty();
    if file.is_some() || !given {
        let recipe = Recipe::read(&file.unwrap_or_else(|| "pocketbox.toml".into()))?;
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
    let cache = vm.cache_dir.clone().unwrap_or_else(cache_dir);
    options.cache = Some(cache.join("packs"));
    run(vm.to_vm_config()?, options)
}

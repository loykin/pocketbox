//! `pocketbox pack`: an executable like this one, with more in its Linux.

mod chunks;
mod erofs;
mod exe;
mod image;
mod recipe;
mod steps;

pub use exe::Given;
pub use image::BUSYBOX;
pub use recipe::Recipe;

use crate::args::CommonVmArgs;
use erofs::{Kind, Node, Tree};
use image::Image;
use pocketbox::places::cache_dir;
use pocketbox_host::files;
use recipe::Step;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use steps::Steps;
use unkernel_rs::{ExecOptions, Vm, VmConfig};
use wasmtime::{Result, bail};

/// The first argument with which a pack ignores the arguments it was made with.
const PLAIN: &str = "--pocketbox";

/// What a recipe can have, for editors.
pub const SCHEMA: &str = include_str!("schema.json");

static GIVEN: OnceLock<Given> = OnceLock::new();

/// What commands in the Linux of this executable get if they are given nothing else.
pub fn given() -> Option<&'static Given> {
    GIVEN.get()
}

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
    let _ = GIVEN.set(pack.given);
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
    /// The executable or image whose Linux to start from, instead of that of this one.
    pub from: Option<PathBuf>,
    /// If there are some, `run` is empty.
    pub steps: Vec<Step>,
    pub given: Given,
    /// Paths of the host that steps never copy: what this makes.
    pub not: Vec<PathBuf>,
    /// Keeps what `run` led to there, and takes it from there.
    pub cache: PathBuf,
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
    /// In an archive, from there on.
    Archive(Arc<File>, u64),
    Made(Vec<u8>),
}

type Root = Tree<Content>;

fn run(vm: &CommonVmArgs, image: Option<Image>, opts: Options) -> Result<i32> {
    let cfg = vm.to_vm_config()?;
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
    if base.is_macho() && !files::SIGNS_FOR_MACOS {
        bail!("an executable for macOS can only be made on macOS, which signs it");
    }

    let origin = match &opts.from {
        _ if image.is_some() => None,
        Some(path) => match exe::of(path)? {
            Some((file, pack)) => {
                provide(file, &pack)?;
                Some(pack)
            }
            None => bail!("{} has no Linux of its own to start from", path.display()),
        },
        None => exe::own()?.map(|(_, pack)| pack),
    };
    let mut given = origin.as_ref().map(|o| o.given.clone()).unwrap_or_default();
    if let Some(image) = &image {
        given.env.clone_from(&image.env);
        given.user = Some(image.user.clone());
        given.workdir.clone_from(&image.workdir);
    }
    given.env.extend(opts.given.env.clone());
    given.user = opts.given.user.clone().or(given.user);
    given.workdir = opts.given.workdir.clone().or(given.workdir);

    let mut root = if !opts.steps.is_empty() {
        let provide = || {
            if let Some(image) = &image {
                unkernel_rs::embedded::provide_root(Arc::new(image::disk(&image.root()?)?));
            }
            Ok(())
        };
        let steps = Steps {
            vm,
            list: &opts.steps,
            base: match &image {
                Some(image) => image.key.clone(),
                None => cache_key(&cfg, origin.as_ref(), &[]),
            },
            provide: &provide,
            env: &given.env,
            workdir: given.workdir.as_deref(),
            not: opts.not.clone(),
            output: &opts.output,
            cache: &opts.cache,
            refresh: opts.refresh,
            timeout: Duration::from_millis(opts.timeout_ms),
        };
        match steps.run()? {
            Ok(archive) => from_archive(archive)?,
            Err(code) => return Ok(code),
        }
    } else if let Some(image) = &image {
        image.root()?
    } else {
        let key = cache_key(&cfg, origin.as_ref(), &opts.run);
        // What the commands take from mounted directories may be other files next time, and the key
        // does not tell. So nothing is taken from the cache then, nor put there.
        let keeps = !opts.run.is_empty() && cfg.mounts.is_empty();
        // To look there counts as a use.
        let kept = match keeps && !opts.refresh {
            true => kept(&opts.cache, &key),
            false => None,
        };
        from_archive(match kept {
            Some(archive) => {
                eprintln!(
                    "The result of the commands is there already (--refresh runs them again)."
                );
                archive
            }
            None => match build(cfg, &opts, keeps.then_some(&key))? {
                Ok(archive) => archive,
                Err(code) => return Ok(code),
            },
        })?
    };
    for (host, guest) in &add {
        add_host(&mut root, host, guest.as_bytes())?;
    }
    if let Some(dir) = &given.workdir {
        root.make_dir(dir.as_bytes())?;
    }
    image::set_env(&mut root, &given.env)?;
    if let Some(user) = &mut given.user {
        *user = image::account(&mut root, user)?;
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
    erofs::write(&root, "kwroot", open, &mut image)?;
    let (size, ends) = image.finish()?;
    let pack = exe::Pack {
        id,
        args: opts.args,
        base: start,
        start,
        size,
        ends,
        given,
    };
    let macho = base.is_macho();
    base.finish(out.as_file_mut(), &pack)?;
    files::make_executable(out.as_file())?;
    if macho {
        exe::sign(out.path(), &opts.sign)?;
    }
    let len = std::fs::metadata(out.path())?.len();
    put_in_place(out, &opts.output)?;
    eprintln!(
        "{}: {} MB, with a Linux root of {} MB",
        opts.output.display(),
        len / 1_000_000,
        size / 1_000_000
    );
    Ok(0)
}

/// Puts a finished file in the place of another. It waits longer for that than for the small files
/// of boxes, as these are large and may have just run.
fn put_in_place(file: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    match files::replace(file, path, Duration::from_secs(10)) {
        Err(e) if files::is_held(&e) => {
            bail!("{} is in use, or may not be replaced: {e}", path.display())
        }
        done => Ok(done?),
    }
}

/// How many results of commands are kept, and how many boxes with those of single steps.
const KEPT: [(&str, usize); 2] = [("tar", 8), ("qcow2", 4)];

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
fn kept(cache: &Path, key: &str) -> Option<File> {
    let path = cache.join(format!("{key}.tar"));
    let file = File::open(&path).ok()?;
    // The one used longest ago goes first.
    if let Ok(file) = File::options().append(true).open(&path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    Some(file)
}

/// Runs the commands in a guest and gives an archive of its files, or a command's exit code. It
/// is kept under `key`, if there is one.
fn build(
    cfg: VmConfig,
    opts: &Options,
    key: Option<&String>,
) -> Result<std::result::Result<File, i32>> {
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
    let mut archive = match key {
        Some(_) => new_archive(&opts.cache)?,
        None => tempfile::NamedTempFile::new()?,
    };
    let code = guest(&vm, &archive_script(), opts.timeout_ms, &mut archive)?;
    vm.shutdown();
    if code != 0 {
        bail!("the guest could not hand over its files");
    }
    let file = archive.reopen()?;
    if let Some(key) = key {
        keep(archive, &opts.cache, key)?;
    }
    Ok(Ok(file))
}

fn new_archive(dir: &Path) -> Result<tempfile::NamedTempFile> {
    std::fs::create_dir_all(dir)?;
    Ok(tempfile::Builder::new().prefix("new-").tempfile_in(dir)?)
}

/// Keeps a result, and forgets others.
fn keep(archive: tempfile::NamedTempFile, dir: &Path, key: &str) -> Result<()> {
    put_in_place(archive, &dir.join(format!("{key}.tar")))?;
    forget_oldest(dir)
}

fn forget_oldest(dir: &Path) -> Result<()> {
    for (kind, count) in KEPT {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == kind) {
                all.push((std::fs::metadata(&path)?.modified()?, path));
            }
        }
        all.sort();
        for (_, path) in all.iter().rev().skip(count) {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// A shell script that writes an archive of the guest's files to its output.
///
/// What the host lends the guest is taken away first, as it is not for those who get the result. The
/// kernel is asked what that is: it knows of links in a path, and of what a command mounted again.
/// To leave these paths out would not do, as the image may have files below them.
fn archive_script() -> String {
    let skip = SKIPPED.map(|(name, _)| name).join("|");
    // The last one first, as it may lie in or over another. Spaces in a path are octal there.
    format!(
        r#"while :; do
            on=
            while read -r _ path kind _; do
                if [ "$kind" = 9p ]; then on=$path; fi
            done < /proc/mounts || exit
            [ "$on" ] || break
            {BUSYBOX} umount -l "$(printf %b "$on")" || exit
        done
        cd / && ls -A | grep -vxE '{skip}' | tar -cf - -T -"#
    )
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

fn mount_points(root: &mut Root) -> Result<()> {
    for (name, mode) in SKIPPED {
        root.put(name.as_bytes(), dir(mode))?;
    }
    Ok(())
}

fn from_archive(archive: File) -> Result<Root> {
    let mut root = Tree::new();
    mount_points(&mut root)?;
    read_archive(&mut root, Arc::new(archive), |_| true)?;
    Ok(root)
}

/// Puts those files of an archive into `root` whose names are `wanted`.
fn read_archive(root: &mut Root, archive: Arc<File>, wanted: fn(&[u8]) -> bool) -> Result<()> {
    (&*archive).seek(SeekFrom::Start(0))?;
    for entry in tar::Archive::new(BufReader::new(&*archive)).entries()? {
        let entry = entry?;
        let path = entry.path_bytes().into_owned();
        if !wanted(path.rsplit(|b| *b == b'/').next().unwrap_or(&path)) {
            continue;
        }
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
                let target = target()?;
                let Some(target) = root.get(&target).or_else(|| root.resolve(&target)) else {
                    bail!("a hard link to a file that is not there");
                };
                root.hard_link(&path, target)?;
                continue;
            }
            T::Regular | T::Continuous | T::GNUSparse => (
                Kind::File {
                    size: entry.size(),
                    content: Content::Archive(archive.clone(), entry.raw_file_position()),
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
    Ok(())
}

/// What a file of the host may do in the guest, where everyone can use what is packed.
fn mode_of(meta: &std::fs::Metadata) -> u16 {
    if meta.is_symlink() {
        return 0o777;
    }
    let mode = files::mode_of(meta);
    mode | (mode & 0o500) >> 3 | (mode & 0o500) >> 6
}

/// When it was changed, in seconds since 1970.
fn time_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |t| t.as_secs())
}

/// Where a link of the host leads, as the guest writes it.
fn target_of(link: &Path) -> Result<String> {
    let target = std::fs::read_link(link)?;
    let Some(target) = target.to_str() else {
        bail!("{}: the link is not Unicode", link.display());
    };
    Ok(files::with_slashes(target))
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
    let (mode, mtime) = (mode_of(meta), time_of(meta));
    let (kind, format) = if meta.is_dir() {
        (Kind::Dir(Default::default()), erofs::S_IFDIR)
    } else if meta.is_symlink() {
        (Kind::Link(target_of(host)?.into()), erofs::S_IFLNK)
    } else if meta.is_file() {
        let kind = Kind::File {
            size: meta.len(),
            content: Content::Host(host.to_path_buf()),
        };
        (kind, erofs::S_IFREG)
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

fn open(content: &Content) -> io::Result<Box<dyn Read + '_>> {
    Ok(match content {
        Content::Host(path) => Box::new(File::open(path)?),
        Content::Archive(archive, at) => {
            let mut archive = &**archive;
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
    // For the commands of the build only.
    if let Some(image) = vm.image.take() {
        if options.from.is_some() {
            bail!("--from and --image name two Linuxes to start from");
        }
        if !image::is_one(Path::new(&image)) {
            bail!("{image:?} is no image with a tag, as debian:13-slim");
        }
        options.from = Some(image.into());
    }
    let mut start = None;
    if file.is_some() || !given {
        let file = file.map_or_else(Recipe::find, Ok)?;
        let recipe = Recipe::read(&file)?;
        vm.mem = recipe.build.mem.unwrap_or(vm.mem);
        vm.cpus = recipe.build.cpus.or(vm.cpus);
        vm.allow_hosts.extend(recipe.build.allow_hosts);
        // What the command line has goes on top of the recipe.
        options.run.splice(0..0, recipe.run);
        options.add.splice(0..0, recipe.add);
        options.steps = recipe.steps;
        options.given = Given {
            env: recipe.env,
            user: recipe.user,
            workdir: recipe.workdir,
        };
        options.from = options.from.or(recipe.from);
        if !given {
            options.output = recipe.output;
        }
        start = recipe.start.filter(|_| options.args.is_empty());
    }
    let extension = std::env::consts::EXE_EXTENSION;
    if options.into.is_none() && !extension.is_empty() && options.output.extension().is_none() {
        options.output.set_extension(extension);
    }
    let cache = vm.cache_dir.clone().unwrap_or_else(cache_dir);
    options.cache = cache.join("packs");
    let image = match &options.from {
        Some(from) if image::is_one(from) => {
            let refresh = options.refresh && !vm.offline;
            Some(Image::read(from, &cache, vm.offline, refresh)?)
        }
        Some(from) if !from.exists() => bail!(
            "there is no {}; an image needs its tag, as debian:13-slim",
            from.display()
        ),
        _ => None,
    };
    options.not = vec![options.output.clone()];
    if let Some(mut start) = start {
        if start.command.is_empty() {
            let command = image.as_ref().map(|image| image.command.clone());
            start.command = command.unwrap_or_default();
            if start.command.is_empty() {
                bail!("start.command is empty, and the image does not say what to start");
            }
        }
        if let Some(state) = &start.state {
            let state = options.output.with_file_name(state);
            let lock = format!("{}.lock", state.display());
            options.not.extend([state, lock.into()]);
        }
        options.args = start.args();
    }
    let Given { env, workdir, .. } = &options.given;
    let ordered = image.is_some() || !env.is_empty() || workdir.is_some();
    if ordered || !options.steps.is_empty() {
        options.steps.extend(options.run.drain(..).map(Step::Run));
    }
    if image.is_some() || !options.steps.is_empty() {
        only_known(&vm)?;
    }
    run(&vm, image, options)
}

/// Steps run in a box, for which most options of a VM mean nothing.
fn only_known(vm: &CommonVmArgs) -> Result<()> {
    use clap::Parser;
    let plain = crate::args::Cli::parse_from(["pocketbox", "fetch-guest"]);
    let crate::args::Commands::FetchGuest { vm: plain } = plain.command else {
        unreachable!()
    };
    let known = CommonVmArgs {
        mem: vm.mem,
        cpus: vm.cpus,
        net: vm.net,
        allow_hosts: vm.allow_hosts.clone(),
        mounts: vm.mounts.clone(),
        cache_dir: vm.cache_dir.clone(),
        offline: vm.offline,
        ..plain
    };
    if format!("{known:?}") != format!("{vm:?}") {
        bail!(
            "steps and images can only be made with --mem, --cpus, --net, --allow-host, --mount, \
             --cache-dir and --offline"
        );
    }
    Ok(())
}

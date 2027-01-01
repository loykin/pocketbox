//! The steps of a recipe, one after the other, in a box of their own. It is in the cache and has a
//! snapshot after each step, so that what comes after a change is all that is done again.

use super::image::BUSYBOX;
use super::recipe::Step;
use super::{archive_script, hex, new_archive};
use crate::args::CommonVmArgs;
use pocketbox::ErrorKind;
use pocketbox::boxes::{self, Open, Settings};
use pocketbox::machine::{Command, Machine};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;
use unkernel_rs::MountSpec;
use wasmtime::{Result, bail, format_err};

/// Where the guest sees what is copied into it. It is not in the result.
const SHARED: &str = "/mnt/pocketbox";

/// Goes into all names in the cache. Another one if what is there is not to be used any more: the first
/// ones may have come of folders that were mounted.
const FORMAT: &str = "steps 2";

/// As large as a box can get.
const SIZE: u64 = 32 << 30;

pub struct Steps<'a> {
    pub vm: &'a CommonVmArgs,
    pub list: &'a [Step],
    /// Tells the Linux they start from.
    pub base: String,
    /// Has a box made from it.
    pub provide: &'a dyn Fn() -> Result<()>,
    pub env: &'a BTreeMap<String, String>,
    pub workdir: Option<&'a str>,
    /// Folders and files of the host that are never copied: what this makes.
    pub not: Vec<PathBuf>,
    /// The file to be made, so that others have a box of their own.
    pub output: &'a Path,
    pub cache: &'a Path,
    pub refresh: bool,
    pub timeout: Duration,
}

/// `path` as it is from the folder `base`, both of the guest.
pub fn joined(base: &str, path: &str) -> String {
    match path {
        path if path.starts_with('/') => path.into(),
        path => format!("{}/{path}", base.trim_end_matches('/')),
    }
}

/// What a step puts into the guest.
struct Copy {
    file: PathBuf,
    /// The name of the file, unless it is a folder.
    name: Option<String>,
}

impl Steps<'_> {
    /// Gives an archive of all files after the last step, or the exit status of the one that failed.
    pub fn run(&self) -> Result<std::result::Result<File, i32>> {
        let shared = tempfile::tempdir()?;
        let mut keys = vec![name_of(&[FORMAT, &self.base])];
        let mut copies = Vec::new();
        for (i, step) in self.list.iter().enumerate() {
            let what = match step {
                Step::Run(command) => {
                    copies.push(None);
                    format!("run {command}")
                }
                Step::Copy { from, to, exclude } => {
                    let file = shared.path().join(i.to_string());
                    let (name, hash) = self.gather(from, exclude, &file)?;
                    let what = format!("copy {name:?} {to} {hash}");
                    copies.push(Some(Copy { file, name }));
                    what
                }
            };
            let around = format!("{:?} {:?}", self.workdir, self.env);
            keys.push(name_of(&[&keys[i], &around, &what]));
        }
        // What the commands take from there may be something else next time, and the keys do not tell.
        let keeps = self.vm.mounts.is_empty();
        let refresh = self.refresh || !keeps;
        let last = keys.last().unwrap();
        if !refresh && let Some(file) = super::kept(self.cache, last) {
            eprintln!("All steps were done already (--refresh does them again).");
            return Ok(Ok(file));
        }

        std::fs::create_dir_all(self.cache)?;
        let output = std::path::absolute(self.output)?.display().to_string();
        // So nothing of it is where others look. It goes after the machine, which has the file.
        let alone = match keeps {
            true => None,
            false => Some(
                tempfile::Builder::new()
                    .prefix("new-")
                    .tempdir_in(self.cache)?,
            ),
        };
        let dir = alone.as_ref().map_or(self.cache, |dir| dir.path());
        let path = dir.join(format!("{}.qcow2", name_of(&[&keys[0], &output])));
        let done = match rewind(&path, &keys[..if refresh { 1 } else { keys.len() }])? {
            Some(done) => done,
            None => {
                (self.provide)()?;
                let _ = std::fs::remove_file(&path);
                boxes::create(&path, SIZE, &Settings::default())?;
                let open = Open::new(&path)?;
                open.snapshot(&keys[0])?;
                open.close()?;
                super::forget_oldest(self.cache)?;
                0
            }
        };
        if done > 0 {
            eprintln!("{done} of {} steps were done already.", self.list.len());
        }
        let machine = self.start(&path, shared.path())?;
        // In memory it would be gone when a later run goes on from a snapshot.
        let tmp = "umount -l /tmp && mkdir -p /tmp && chmod 1777 /tmp";
        self.quiet(self.tool(&machine, &["sh", "-c", tmp]))?;
        if let Some(dir) = self.workdir {
            self.quiet(self.tool(&machine, &["mkdir", "-p", dir]))?;
        }
        for (i, step) in self.list.iter().enumerate().skip(done) {
            match (step, &copies[i]) {
                (Step::Run(command), _) => {
                    eprintln!("+ {command}");
                    let run = machine.command(["/bin/sh", "-c", command]).user("root");
                    let run = run.folder(self.workdir.unwrap_or("/"));
                    let run = self.env.iter().fold(run, |run, (k, v)| run.env(k, v));
                    let code = self.follow(run, &mut io::stderr())?;
                    if code != 0 {
                        eprintln!("pocketbox error: {command:?} ended with {code}");
                        machine.stop()?;
                        return Ok(Err(code));
                    }
                }
                (Step::Copy { from, to, .. }, Some(copy)) => {
                    eprintln!("+ copy {} to {to}", from.display());
                    self.put(&machine, copy, i, to)?;
                    // Windows may not let go of it yet; the folder goes at the end.
                    let _ = std::fs::remove_file(&copy.file);
                }
                _ => unreachable!("each copy was gathered"),
            }
            if keeps {
                machine.snapshot(&keys[i + 1])?;
            }
        }
        let mut archive = new_archive(self.cache)?;
        let pack = self.tool(&machine, &["sh", "-c", &archive_script()]);
        let code = self.follow(pack, &mut archive)?;
        if code != 0 {
            bail!("the guest could not hand over its files");
        }
        machine.stop()?;
        let file = archive.reopen()?;
        if keeps {
            super::keep(archive, self.cache, last)?;
        }
        Ok(Ok(file))
    }

    fn start(&self, path: &Path, shared: &Path) -> Result<Machine> {
        let mut start = Machine::open(path).share_read_only(shared, SHARED);
        // What the command line has if nothing is said is for small things.
        if self.vm.mem != crate::args::DEFAULT_MEM {
            start = start.memory(self.vm.mem);
        }
        if let Some(cpus) = self.vm.cpus {
            start = start.cpus(cpus);
        }
        for host in &self.vm.allow_hosts {
            start = start.allow_host(host);
        }
        if self.vm.net && self.vm.allow_hosts.is_empty() {
            start = start.allow_internet();
        }
        for mount in &self.vm.mounts {
            let mount = MountSpec::parse(mount)?;
            if mount.copy_on_write {
                bail!("a folder for steps cannot be :cow");
            }
            start = if mount.read_only {
                start.share_read_only(mount.host_path, mount.guest_path)
            } else {
                start.share(mount.host_path, mount.guest_path)
            };
        }
        Ok(start.start()?)
    }

    /// A command of the kernel's own busybox, as the image may have no such thing.
    fn tool<'m>(&self, machine: &'m Machine, args: &[&str]) -> Command<'m> {
        let command = machine.command([&[BUSYBOX], args].concat());
        let dir = Path::new(BUSYBOX).parent().unwrap().to_str().unwrap();
        command.user("root").folder("/").env("PATH", dir)
    }

    fn quiet(&self, command: Command) -> Result<()> {
        command.timeout(self.timeout).output()?.success()?;
        Ok(())
    }

    /// Runs it with its output to `out`, and gives its exit status.
    fn follow(&self, command: Command, out: &mut (dyn Write + Send)) -> Result<i32> {
        let process = command.spawn()?;
        let (over, is_over) = channel::<()>();
        let (written, late) = std::thread::scope(|scope| {
            let errors = scope.spawn(|| pass(|to| process.read_errors(to), &mut io::stderr()));
            let (process, limit) = (&process, self.timeout);
            let watch = scope.spawn(move || {
                let late = is_over.recv_timeout(limit) == Err(RecvTimeoutError::Timeout);
                if late {
                    process.kill();
                }
                late
            });
            let written = pass(|to| process.read(to), out);
            if written.is_err() {
                process.kill();
            }
            let _ = errors.join();
            drop(over);
            (written, watch.join().unwrap_or(false))
        });
        written?;
        let code = process.wait()?.code;
        if late {
            bail!("it took longer than {:?} (--timeout-ms)", self.timeout);
        }
        Ok(code)
    }

    fn put(&self, machine: &Machine, copy: &Copy, i: usize, to: &str) -> Result<()> {
        let to = joined(self.workdir.unwrap_or("/"), to);
        let from = format!("{SHARED}/{i}");
        // A file goes into a folder, or becomes `to` itself, as with `cp`.
        let script = r#"set -e
            if [ -z "$3" ]; then mkdir -p "$2"; exec tar -xf "$1" -C "$2"; fi
            to=$2
            case $to in */|*/.) mkdir -p "$to" ;; esac
            if [ -d "$to" ]; then to=${to%/}/$3; else mkdir -p "$(dirname "$to")"; fi
            new=$to.new-$$
            mkdir "$new"
            tar -xf "$1" -C "$new"
            mv -f "$new/file" "$to"
            rmdir "$new""#;
        let name = copy.name.as_deref().unwrap_or("");
        self.quiet(self.tool(machine, &["sh", "-c", script, "sh", &from, &to, name]))
            .map_err(|e| format_err!("copy to {to}: {e}"))
    }

    /// Writes what is at `from` to the archive `file`. Gives its name, if it is a file, and a hash
    /// of all but the times.
    fn gather(
        &self,
        from: &Path,
        exclude: &[String],
        file: &Path,
    ) -> Result<(Option<String>, String)> {
        let wrong = |e: io::Error| format_err!("copy {}: {e}", from.display());
        let meta = std::fs::metadata(from).map_err(wrong)?;
        let mut tar = tar::Builder::new(io::BufWriter::new(File::create(file)?));
        let mut hash = Sha256::new();
        let name = if meta.is_dir() {
            let not: Vec<_> = self
                .not
                .iter()
                .filter_map(|p| p.canonicalize().ok())
                .collect();
            let root = from.canonicalize().map_err(wrong)?;
            add_folder(&mut tar, &mut hash, &root, "", exclude, &not)?;
            None
        } else {
            let real = from.canonicalize().map_err(wrong)?;
            add(&mut tar, &mut hash, &real, "file")?;
            // Its own name, not that of what it leads to.
            let name = from.file_name().and_then(|n| n.to_str());
            Some(
                name.ok_or_else(|| format_err!("{}: no name", from.display()))?
                    .to_string(),
            )
        };
        tar.into_inner()?.flush()?;
        Ok((name, hex(&hash.finalize())))
    }
}

/// Hands on what `read` gives until there is no more.
fn pass(read: impl Fn(&mut [u8]) -> usize, out: &mut (dyn Write + Send)) -> io::Result<()> {
    let mut buf = vec![0; 1 << 16];
    loop {
        match read(&mut buf) {
            0 => return out.flush(),
            n => out.write_all(&buf[..n])?,
        }
        out.flush()?;
    }
}

/// Goes back to the last of the snapshots `keys` in the box, and says which it is; None without a
/// box that can be used. What is not one of them goes.
fn rewind(path: &Path, keys: &[String]) -> Result<Option<usize>> {
    if !path.exists() {
        return Ok(None);
    }
    let back = || -> pocketbox::Result<Option<usize>> {
        let open = Open::new(path)?;
        let is_there = |key: &String| open.snapshots().iter().any(|s| s.name == *key);
        let Some(last) = keys.iter().rposition(is_there) else {
            return Ok(None);
        };
        open.restore(&keys[last])?;
        for old in open.snapshots() {
            if !keys[..=last].contains(&old.name) {
                open.delete_snapshot(&old.name)?;
            }
        }
        open.close()?;
        Ok(Some(last))
    };
    match back() {
        Err(e) if e.kind() == ErrorKind::Busy => {
            bail!("the same is being made already; try again after that")
        }
        // Whatever is wrong with it, a new one is as good.
        Err(_) => Ok(None),
        Ok(last) => {
            if let Ok(file) = File::options().append(true).open(path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            Ok(last)
        }
    }
}

fn name_of(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(env!("CARGO_PKG_VERSION"));
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hex(&hash.finalize()[..16])
}

type Tar = tar::Builder<io::BufWriter<File>>;

/// Adds what is in the folder `host`, which is `at` below what is copied.
fn add_folder(
    tar: &mut Tar,
    hash: &mut Sha256,
    host: &Path,
    at: &str,
    exclude: &[String],
    not: &[PathBuf],
) -> Result<()> {
    let mut entries = std::fs::read_dir(host)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            bail!("{}: the name is not Unicode", path.display());
        };
        let below = format!("{at}{name}");
        if exclude.iter().any(|e| e.trim_matches('/') == below) || not.contains(&path) {
            continue;
        }
        add(tar, hash, &path, &below)?;
        if entry.file_type()?.is_dir() {
            add_folder(tar, hash, &path, &format!("{below}/"), exclude, not)?;
        }
    }
    Ok(())
}

/// Adds one file, link or folder as `name`. It belongs to root.
fn add(tar: &mut Tar, hash: &mut Sha256, host: &Path, name: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(host)?;
    let mut header = tar::Header::new_gnu();
    let mode = super::mode_of(&meta);
    header.set_mode(mode.into());
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(super::time_of(&meta));
    let mut note = |kind: &str, size: usize| {
        let text = format!("{kind} {mode:o} {} {size} ", name.len());
        hash.update(text + name);
    };
    if meta.is_symlink() {
        let target = super::target_of(host)?;
        note("link", target.len());
        hash.update(&target);
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, name, &target)?;
    } else if meta.is_dir() {
        note("folder", 0);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        tar.append_data(&mut header, format!("{name}/"), io::empty())?;
    } else if meta.is_file() {
        note("file", meta.len() as usize);
        header.set_size(meta.len());
        let content = Hashing {
            from: File::open(host)?.take(meta.len()),
            hash,
            left: meta.len(),
        };
        tar.append_data(&mut header, name, content)
            .map_err(|e| format_err!("{}: {e}", host.display()))?;
    } else {
        bail!("{}: neither a file nor a folder", host.display());
    }
    Ok(())
}

/// Hashes what is read, of which there have to be `left` bytes.
struct Hashing<'a, R> {
    from: R,
    hash: &'a mut Sha256,
    left: u64,
}

impl<R: Read> Read for Hashing<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.from.read(buf)?;
        if count == 0 && self.left > 0 && !buf.is_empty() {
            return Err(io::Error::other("it became shorter while it was read"));
        }
        self.left -= count as u64;
        self.hash.update(&buf[..count]);
        Ok(count)
    }
}

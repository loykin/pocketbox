//! A container image as the Linux of an executable.

use super::erofs::{self, Kind};
use super::{Content, Root, dir, file, hex, read_archive};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use unkernel_rs::oci::{fetch_oci_image, parse_image_ref};
use wasmtime::{Result, bail, format_err};

/// The processor of the Linux inside, as images name it.
const ARCH: &str = "arm64";

/// Where the kernel's own busybox is once the guest runs, whatever the image has.
pub const BUSYBOX: &str = "/run/kw-lower/bin/busybox";

/// Goes up when what [`Image::root`] adds changes.
const ADDED: u32 = 1;

/// How its maker wants an image to be used.
#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Wishes {
    env: Option<Vec<String>>,
    user: Option<String>,
    working_dir: Option<String>,
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Config {
    architecture: Option<String>,
    config: Option<Wishes>,
}

enum From {
    Registry {
        name: String,
        cache: PathBuf,
        offline: bool,
    },
    /// What `docker save` wrote, and the names of the layers in it.
    Archive(PathBuf, Vec<String>),
}

pub struct Image {
    from: From,
    /// Tells it from others.
    pub key: String,
    pub env: BTreeMap<String, String>,
    /// Root if it does not say, as elsewhere: it may have no `user`, which is who we take.
    pub user: String,
    pub workdir: Option<String>,
    /// What it starts if nothing else is named.
    pub command: Vec<String>,
}

/// Whether `from` names an image and not an executable: it has a tag or a digest, or is an archive.
pub fn is_one(from: &Path) -> bool {
    let name = from.to_str().unwrap_or("");
    let last = name.rsplit('/').next().unwrap_or("");
    from.extension().is_some_and(|e| e == "tar")
        // C:\tools is a path.
        || (last.contains([':', '@']) && !name.contains('\\') && parse_image_ref(name).is_ok())
}

impl Image {
    pub fn read(name: &Path, cache: &Path, offline: bool, refresh: bool) -> Result<Self> {
        let shown = name.display();
        let wrong = |e| format_err!("{shown}: {e}");
        if name.extension().is_some_and(|e| e == "tar") {
            return Self::read_archive(name).map_err(wrong);
        }
        let from = From::Registry {
            name: name.to_str().unwrap_or("").into(),
            cache: cache.into(),
            offline,
        };
        let From::Registry { name, .. } = &from else {
            unreachable!()
        };
        let image = fetch_oci_image(name, ARCH, cache, offline, refresh, None)?;
        let Some(config) = image.config.image else {
            bail!("{name}: fetch it once without --offline");
        };
        let config = serde_json::from_value(config).map_err(|e| wrong(e.into()))?;
        Self::new(from, &image.digests, config).map_err(wrong)
    }

    fn read_archive(path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Entry {
            config: String,
            layers: Vec<String>,
        }
        let list = from_tar(path, "manifest.json")?;
        let mut list: Vec<Entry> = serde_json::from_slice(&list)?;
        let (Some(image), true) = (list.pop(), list.is_empty()) else {
            bail!("it has to have one image, as `docker save` writes it");
        };
        let config = from_tar(path, &image.config)?;
        // It has the digests of what is in the layers.
        let digest = hex(&Sha256::digest(&config));
        let config = serde_json::from_slice(&config)?;
        Self::new(From::Archive(path.into(), image.layers), &[digest], config)
    }

    fn new(from: From, digests: &[String], config: Config) -> Result<Self> {
        if let Some(other) = config.architecture.filter(|a| a != ARCH) {
            bail!(
                "the image is for {other}, and the Linux inside is {ARCH} on every computer: \
                 build it for that, as with `docker build --platform linux/{ARCH}`"
            );
        }
        let wishes = config.config.unwrap_or_default();
        let some = |text: Option<String>| text.filter(|t| !t.is_empty());
        let mut command = wishes.entrypoint.unwrap_or_default();
        command.extend(wishes.cmd.unwrap_or_default());
        let env = wishes.env.unwrap_or_default();
        let mut hash = Sha256::new();
        hash.update(format!("image {ADDED} {digests:?}"));
        Ok(Self {
            from,
            key: hex(&hash.finalize()[..16]),
            env: env
                .iter()
                .filter_map(|e| e.split_once('='))
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            user: some(wishes.user).unwrap_or_else(|| "root".into()),
            workdir: some(wishes.working_dir),
            command,
        })
    }

    /// Its files, with what the kernel needs to start them.
    pub fn root(&self) -> Result<Root> {
        let mut root = Root::new();
        let mut add = |layer: File| add_layer(&mut root, Arc::new(layer));
        match &self.from {
            From::Registry {
                name,
                cache,
                offline,
            } => {
                fetch_oci_image(name, ARCH, cache, *offline, false, Some(&mut add))?;
            }
            From::Archive(path, layers) => {
                for layer in layers {
                    let mut file = tempfile::tempfile()?;
                    let mut found = false;
                    each_named(path, layer, |entry| {
                        found = true;
                        unpack(entry, &mut file)
                    })?;
                    if !found {
                        bail!("{}: it has no {layer}", path.display());
                    }
                    file.seek(SeekFrom::Start(0))?;
                    add(file)?;
                }
            }
        }
        if root.resolve(b"/bin/sh").is_none() {
            bail!("the image has no /bin/sh, which it needs to be started");
        }
        prepare(&mut root)?;
        Ok(root)
    }
}

/// Copies a layer, which may be compressed.
fn unpack(from: &mut dyn Read, to: &mut File) -> Result<()> {
    let mut start = [0; 4];
    let mut count = 0;
    while count < start.len() {
        match from.read(&mut start[count..])? {
            0 => break,
            n => count += n,
        }
    }
    let mut all = (&start[..count]).chain(from);
    if start == [0x28, 0xb5, 0x2f, 0xfd] {
        bail!("a layer is compressed with zstd, which is not supported");
    }
    if start.starts_with(&[0x1f, 0x8b]) {
        std::io::copy(&mut flate2::read::MultiGzDecoder::new(all), to)?;
    } else {
        std::io::copy(&mut all, to)?;
    }
    Ok(())
}

/// Calls `each` for the entry `name` of a tar file. A link stands for what it leads to.
fn each_named(
    path: &Path,
    name: &str,
    mut each: impl FnMut(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut name = name.to_string();
    for _ in 0..4 {
        let mut link = None;
        for entry in tar::Archive::new(File::open(path)?).entries()? {
            let mut entry = entry?;
            if entry.path_bytes() != name.as_bytes() {
                continue;
            }
            // Docker had the same layer once, and links to it.
            match entry.link_name()? {
                Some(target) if entry.header().entry_type().is_symlink() => {
                    let from = Path::new(&name).parent().unwrap_or(Path::new(""));
                    link = Some(super::steps::joined(
                        &from.to_string_lossy(),
                        &target.to_string_lossy(),
                    ));
                }
                Some(target) => link = Some(target.to_string_lossy().into_owned()),
                None => return each(&mut entry),
            }
        }
        match link {
            Some(target) => name = target.trim_start_matches('/').into(),
            None => return Ok(()),
        }
    }
    bail!("too many links")
}

fn from_tar(path: &Path, name: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    each_named(path, name, |entry| {
        entry.take(16 << 20).read_to_end(&mut out)?;
        Ok(())
    })?;
    if out.is_empty() {
        bail!("it has no {name}: is it an image, as `docker save` writes it?");
    }
    Ok(out)
}

/// Puts a layer on top of what is there.
pub fn add_layer(root: &mut Root, layer: Arc<File>) -> Result<()> {
    // What it takes away is below it, wherever in the layer that is said.
    (&*layer).seek(SeekFrom::Start(0))?;
    for entry in tar::Archive::new(std::io::BufReader::new(&*layer)).entries()? {
        let entry = entry?;
        let path = entry.path_bytes();
        let slash = path.iter().rposition(|b| *b == b'/').map_or(0, |at| at + 1);
        let (parent, name) = path.split_at(slash);
        if name == b".wh..wh..opq" {
            root.clear(parent);
        } else if let Some(name) = name.strip_prefix(b".wh.") {
            root.remove(parent, name);
        }
    }
    read_archive(root, layer, |name| !name.starts_with(b".wh."))
}

/// The kernel brings its tools with it, and looks for an init and what that is to start.
fn prepare(root: &mut Root) -> Result<()> {
    super::mount_points(root)?;
    let init = format!("#!{BUSYBOX} sh\nexec {BUSYBOX} init\n");
    let inittab = "::sysinit:/usr/lib/kw/rc\n\
                   ::sysinit:/usr/lib/kw/welcome\n\
                   ::sysinit:/usr/lib/kw/net\n\
                   hvc0::respawn:/usr/bin/kwbox tty login\n\
                   ::respawn:/usr/bin/kwbox tty serve\n\
                   ::shutdown:/usr/lib/kw/shutdown\n";
    let made = |mode, text: &str| file(mode, Content::Made(text.into()));
    root.put(b"/usr/local/sbin/kw-init", made(0o755, &init))?;
    root.put(b"/etc/inittab", made(0o644, inittab))?;
    // Under this name the changes to it are kept on a disk.
    root.put(b"/usr/lib/kw-distro", made(0o644, "image\n"))?;
    // Docker makes this when it starts a container.
    let empty = match root.resolve(b"/etc/hosts").map(|at| &root.nodes[at].kind) {
        Some(Kind::File { size, .. }) => *size == 0,
        _ => true,
    };
    if empty {
        let hosts = "127.0.0.1\tlocalhost unkernel\n::1\tlocalhost\n";
        root.put(b"/etc/hosts", made(0o644, hosts))?;
    }
    if root.resolve(b"/etc/passwd").is_none() {
        root.put(
            b"/etc/passwd",
            made(0o644, "root:x:0:0:root:/root:/bin/sh\n"),
        )?;
    }
    if root.resolve(b"/etc/profile").is_none() {
        let profile = "for f in /etc/profile.d/*.sh; do [ -r \"$f\" ] && . \"$f\"; done\nunset f\n";
        root.put(b"/etc/profile", made(0o644, profile))?;
    }
    if root.resolve(b"/root").is_none() {
        root.put(b"/root", dir(0o700))?;
    }
    Ok(())
}

/// Has shells set `env`, as others get it from the host.
pub fn set_env(root: &mut Root, env: &BTreeMap<String, String>) -> Result<()> {
    if env.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for (name, value) in env {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if name.is_empty()
            || !name.chars().all(valid)
            || name.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        text += &format!("export {name}='{}'\n", value.replace('\'', r"'\''"));
    }
    root.put(
        b"/etc/profile.d/pocketbox.sh",
        file(0o644, Content::Made(text.into())),
    )?;
    Ok(())
}

/// The account of `user`, a name or a number that may have a group behind a `:`. A number without
/// one gets it, as the guest starts nothing for others.
pub fn account(root: &mut Root, user: &str) -> Result<String> {
    // The group is that of the account.
    let (user, group) = user.split_once(':').unwrap_or((user, "0"));
    if user == "root" || user == "0" {
        return Ok("root".into());
    }
    let mut text = Vec::new();
    if let Some(at) = root.resolve(b"/etc/passwd")
        && let Kind::File { content, size } = &root.nodes[at].kind
    {
        super::open(content)?.take(*size).read_to_end(&mut text)?;
    }
    let has = |line: &[u8]| {
        let mut parts = line.split(|b| *b == b':');
        parts.next() == Some(user.as_bytes()) || parts.nth(1) == Some(user.as_bytes())
    };
    if text.split(|b| *b == b'\n').any(has) {
        return Ok(user.into());
    }
    if user.parse::<u32>().is_err() {
        bail!("there is no user {user} in /etc/passwd of the guest; `user` names another one");
    }
    let group = group.parse().unwrap_or(0u32);
    if text.last().is_some_and(|b| *b != b'\n') {
        text.push(b'\n');
    }
    text.extend(format!("u{user}:x:{user}:{group}::/:/bin/sh\n").bytes());
    root.put(b"/etc/passwd", file(0o644, Content::Made(text)))?;
    Ok(user.into())
}

/// The root as a disk, uncompressed: it is only read once or twice.
pub fn disk(root: &Root) -> Result<Disk> {
    let mut out = std::io::BufWriter::new(tempfile::tempfile()?);
    erofs::write(root, "kwroot", super::open, &mut out)?;
    let file = out.into_inner().map_err(|e| e.into_error())?;
    let size = file.metadata()?.len();
    Ok(Disk { file, size })
}

pub struct Disk {
    file: File,
    size: u64,
}

impl unkernel_rs::disk::Image for Disk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, dst: &mut [u8], off: u64) -> std::io::Result<()> {
        pocketbox_host::files::read_exact_at(&self.file, dst, off)
    }
}

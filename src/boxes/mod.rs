//! Boxes: a Linux with all that was done in it, in one qcow2 file. It has three parts: how the box
//! starts, the Linux it was made from, which stays as it is, and a file system with all changes.

pub mod backup;
pub mod control;
mod overlay;
mod parts;
pub mod paused;
mod qcow2;
pub mod running;
mod s3;
pub mod session;

pub use qcow2::{Busy, Snapshot, is_busy, is_one};
pub use running::{Plan, Running};

use parts::{MARGIN, Part};
use qcow2::Qcow2;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unkernel_rs::embedded::{Disks, Image};
use unkernel_rs::{PortForward, Vm, VmConfig};
use wasmtime::{Result, bail, format_err};

const NAMES: [&str; 3] = ["pocketbox-settings", "pocketbox-linux", "pocketbox-data"];
const SETTINGS_SIZE: u64 = 1 << 20;

/// How a box starts. The guest cannot get at it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Settings {
    /// How the box is made, for later versions of this program. The first ones did not say it.
    #[serde(default = "format")]
    pub format: u32,
    #[serde(default)]
    pub mem: Option<u32>,
    #[serde(default)]
    pub cpus: Option<u32>,
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Ports of this computer that lead into the box.
    #[serde(default)]
    pub publish: Vec<String>,
}

/// What a box was before it was last made what it had been.
pub const BEFORE_RESTORE: &str = "before-restore";

/// Among the hosts: all of them.
pub const ALL_HOSTS: &str = "*";

const FORMAT: u32 = 1;

fn format() -> u32 {
    FORMAT
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            format: FORMAT,
            mem: None,
            cpus: None,
            allow_hosts: Vec::new(),
            publish: Vec::new(),
        }
    }
}

impl Settings {
    /// A VM with these, that has no disks of a box yet.
    pub fn vm_config(&self) -> Result<VmConfig> {
        let mut cfg = VmConfig {
            memory_mib: self.mem.unwrap_or(1024),
            // The same number on every host, so that what one pauses can go on on another.
            cpus: self.cpus.unwrap_or(4),
            cache_dir: Some(crate::places::cache_dir()),
            ..VmConfig::default()
        };
        for port in &self.publish {
            let port = PortForward::parse(port).map_err(|e| format_err!("{e}"))?;
            cfg.net.port_forwards.push(port);
        }
        let all = self.allow_hosts.iter().any(|h| h == ALL_HOSTS);
        if !all {
            cfg.net.allow_hosts.clone_from(&self.allow_hosts);
        }
        // With ports only, others get in, and nothing out.
        cfg.net.enabled = !self.allow_hosts.is_empty() || !self.publish.is_empty();
        cfg.net.deny_all_egress = self.allow_hosts.is_empty() && !self.publish.is_empty();
        Ok(cfg)
    }

    /// What the user of a computer has to agree to before the box gets it there.
    fn wants(&self) -> Vec<String> {
        let ports = self.publish.iter().map(|port| format!("port {port}"));
        self.allow_hosts.iter().cloned().chain(ports).collect()
    }
}

pub struct Open {
    disk: Arc<Qcow2>,
    id: String,
    settings_at: u64,
    /// For the VM.
    pub(crate) disks: Disks,
    pub settings: Settings,
    /// Of the guest, if it was paused.
    pub memory: Arc<paused::Memory>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Makes a box at `path` that has the Linux of this executable.
pub fn create(path: &Path, size: u64, settings: &Settings) -> Result<()> {
    crate::prepare();
    let (file, image, template) = Vm::disk_sources(&settings.vm_config()?)?;
    let linux: Arc<dyn Image> = match image {
        Some(image) => image,
        None => Arc::new(Plain {
            size: file.metadata()?.len(),
            file,
        }),
    };
    let mib = |bytes: u64| bytes.next_multiple_of(1 << 20);
    let linux_at = MARGIN + SETTINGS_SIZE;
    let data_at = linux_at + mib(linux.size());
    let template = Template::read(&template)?;
    let least = data_at + template.size + MARGIN;
    if size < least {
        bail!("a box from this Linux needs at least {} MiB", least >> 20);
    }
    let mut id = [0; 16];
    id.copy_from_slice(&random()?);
    let disk = Qcow2::create(path, size)?;
    let made = (|| {
        let parts = [MARGIN..linux_at, linux_at..data_at, data_at..size - MARGIN];
        let named: Vec<_> = NAMES.into_iter().zip(parts).collect();
        parts::write(&disk, id, &named)?;
        write_settings(&disk, MARGIN, settings)?;
        let mut buf = vec![0; 1 << 20];
        for at in (0..linux.size()).step_by(buf.len()) {
            let count = (linux.size() - at).min(buf.len() as u64) as usize;
            linux.read_at(&mut buf[..count], at)?;
            for (i, part) in buf[..count].chunks(1 << 16).enumerate() {
                if part.iter().any(|b| *b != 0) {
                    disk.write_at(part, linux_at + at + ((i as u64) << 16))?;
                }
            }
        }
        for (at, block) in template.blocks() {
            disk.write_at(block, data_at + at)?;
        }
        disk.close()
    })();
    if made.is_err() {
        drop(disk);
        let _ = std::fs::remove_file(path);
    }
    made?;
    grant(&hex(&id), &settings.wants())
}

/// 16 bytes nobody else has.
fn random() -> Result<[u8; 16]> {
    use std::hash::{BuildHasher, RandomState};
    let mut out = [0; 16];
    for half in out.chunks_mut(8) {
        let now = std::time::SystemTime::now();
        half.copy_from_slice(&RandomState::new().hash_one(now).to_le_bytes());
    }
    Ok(out)
}

fn write_settings(disk: &Qcow2, at: u64, settings: &Settings) -> Result<()> {
    let mut text = serde_json::to_vec(settings)?;
    if text.len() as u64 >= SETTINGS_SIZE {
        bail!("too many settings");
    }
    text.resize(text.len().next_multiple_of(1 << 16), 0);
    disk.write_at(&text, at)?;
    Ok(())
}

/// What a box that does not run was doing when it was paused, if it was.
pub fn paused(path: &Path) -> Result<Option<paused::Info>> {
    paused::Memory::new(Arc::new(Qcow2::open(path, false)?)).info()
}

impl Open {
    pub fn new(path: &Path) -> Result<Self> {
        Self::with(path, Qcow2::open(path, true)?)
    }

    /// Opens it for a run whose changes are forgotten. Many can have it so at the same time.
    pub fn temporary(path: &Path) -> Result<Self> {
        let mut open = Self::with(path, Qcow2::open_shared(path)?)?;
        let data = &mut open.disks.data.1;
        *data = Arc::new(overlay::Overlay::new(data.clone())?);
        Ok(open)
    }

    /// Drops it with `others` that have its disks, and waits until its file is free: whoever asked
    /// for the end may want that at once, and threads may still have it for a moment.
    pub(crate) fn drop_with(self: Arc<Self>, others: impl Sized) {
        let disk = Arc::downgrade(&self.disk);
        drop((self, others));
        let end = Instant::now() + Duration::from_secs(2);
        while disk.strong_count() > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn with(path: &Path, disk: Qcow2) -> Result<Self> {
        let disk = Arc::new(disk);
        let wrong = |e| format_err!("{}: {e}", path.display());
        let (id, [settings, linux, data]) = parts::read(&*disk, NAMES).map_err(wrong)?;
        let mut text = vec![0; (settings.end - settings.start).min(SETTINGS_SIZE) as usize];
        disk.read_at(&mut text, settings.start)?;
        let end = text.iter().position(|b| *b == 0).unwrap_or(text.len());
        let damaged = |e| wrong(format_err!("its settings are damaged: {e}"));
        let text: serde_json::Value = serde_json::from_slice(&text[..end]).map_err(damaged)?;
        if text["format"].as_u64().is_some_and(|f| f > FORMAT.into()) {
            let newer = "it was made or changed by a newer pocketbox, which it needs";
            return Err(wrong(format_err!("{newer}")));
        }
        let parsed = serde_json::from_value(text).map_err(damaged)?;
        let part = |range, writable| -> Arc<dyn Image> {
            Arc::new(Part {
                disk: disk.clone(),
                range,
                writable,
            })
        };
        let memory = Arc::new(paused::Memory::new(disk.clone()));
        let data = paused::Data {
            part: part(data, true),
            memory: memory.clone(),
        };
        let disks = Disks {
            root: part(linux, false),
            data: (Arc::new(disk.file()?), Arc::new(data)),
        };
        Ok(Self {
            disks,
            id: hex(&id),
            settings_at: settings.start,
            settings: parsed,
            memory,
            disk,
        })
    }

    /// Changes the settings, which the user of this computer wants so.
    pub fn save(&self) -> Result<()> {
        write_settings(&self.disk, self.settings_at, &self.settings)?;
        grant(&self.id, &self.settings.wants())
    }

    /// The user of this computer wants it to have what `settings` ask for, too.
    pub fn trust(&self, settings: &Settings) -> Result<()> {
        let mut all = grants()?.remove(&self.id).unwrap_or_default();
        for want in settings.wants() {
            if !all.contains(&want) {
                all.push(want);
            }
        }
        grant(&self.id, &all)
    }

    /// What `settings` ask for that the user of this computer did not allow yet. Whoever made a
    /// box elsewhere, or a guest that could write to its file, may have put anything into it, so
    /// `trust` is to be called only after they did.
    pub fn not_allowed(&self, settings: &Settings) -> Result<Vec<String>> {
        let granted = grants()?.remove(&self.id).unwrap_or_default();
        let mut wants = settings.wants();
        wants.retain(|want| !granted.contains(want));
        Ok(wants)
    }

    /// The snapshots, the oldest first.
    pub fn snapshots(&self) -> Vec<Snapshot> {
        self.disk.snapshots()
    }

    pub fn snapshot(&self, name: &str) -> Result<()> {
        if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
            bail!("a snapshot needs a name of up to 100 letters");
        }
        if self.snapshots().iter().any(|s| s.name == name) {
            bail!("there is a snapshot {name} already");
        }
        self.disk.snapshot(name)?;
        Ok(())
    }

    fn find(&self, name: &str) -> Result<String> {
        match self.snapshots().into_iter().rfind(|s| s.name == name) {
            Some(snapshot) => Ok(snapshot.id),
            None => bail!("there is no snapshot {name:?}"),
        }
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<()> {
        self.disk.delete(&self.find(name)?)
    }

    /// Makes the box what it was, but for its settings: what it may do now is not for its past to
    /// say. What it is now becomes the snapshot `BEFORE_RESTORE`, in place of the last one.
    pub fn restore(&self, name: &str) -> Result<()> {
        let id = self.find(name)?;
        // More than one if this was killed before.
        let mut old = self.snapshots();
        old.retain(|s| s.name == BEFORE_RESTORE);
        self.disk.snapshot(BEFORE_RESTORE)?;
        self.disk.restore(&id)?;
        write_settings(&self.disk, self.settings_at, &self.settings)?;
        for old in old {
            self.disk.delete(&old.id)?;
        }
        Ok(())
    }

    pub fn close(&self) -> Result<()> {
        self.disk.close()
    }
}

/// The hosts and ports allowed on this computer, by box.
fn grants() -> Result<BTreeMap<String, Vec<String>>> {
    match std::fs::read(grants_file()?) {
        Ok(text) => Ok(serde_json::from_slice(&text)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn grants_file() -> Result<PathBuf> {
    Ok(crate::places::data_dir()?.join("allowed-network.json"))
}

fn grant(id: &str, wanted: &[String]) -> Result<()> {
    let path = grants_file()?;
    let mut all = grants()?;
    if all.get(id).map_or(&[][..], |h| h) == wanted {
        return Ok(());
    }
    all.insert(id.into(), wanted.to_vec());
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec_pretty(&all)?)?;
    file.persist(&path)?;
    Ok(())
}

/// The folder a box sees when none is named: the current one, unless that is far more than a
/// project.
pub fn work_folder() -> Result<Option<PathBuf>> {
    let dir = std::env::current_dir()?;
    let real = dir.canonicalize()?;
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .and_then(|home| Path::new(&home).canonicalize().ok());
    let too_much = real.parent().is_none() || home.is_some_and(|home| home.starts_with(&real));
    Ok((!too_much).then_some(dir))
}

struct Plain {
    file: Arc<std::fs::File>,
    size: u64,
}

impl Image for Plain {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        use std::io::{Seek, SeekFrom};
        let mut file = &*self.file;
        file.seek(SeekFrom::Start(off))?;
        file.read_exact(dst)
    }
}

/// An empty file system as unkernel has it: the blocks that are not zeros.
struct Template {
    size: u64,
    block: usize,
    places: Vec<u64>,
    data: Vec<u8>,
}

impl Template {
    fn read(bytes: &[u8]) -> Result<Self> {
        let mut raw = Vec::new();
        if bytes.starts_with(&[0x1f, 0x8b]) {
            flate2::read::GzDecoder::new(bytes).read_to_end(&mut raw)?;
        } else {
            raw.extend(bytes);
        }
        let word = |at: usize| {
            raw.get(at..at + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let long = |at: usize| {
            raw.get(at..at + 8)
                .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        };
        let parsed = (|| {
            raw.starts_with(b"KWSPARS1").then_some(())?;
            let (size, block, count) = (long(8)?, word(16)? as usize, word(20)? as usize);
            let places = (0..count)
                .map(|i| long(24 + i * 8))
                .collect::<Option<Vec<_>>>()?;
            let data = raw.get(24 + count * 8..)?.to_vec();
            (data.len() == count * block).then_some(Self {
                size,
                block,
                places,
                data,
            })
        })();
        parsed.ok_or_else(|| format_err!("the template of the data disk is damaged"))
    }

    fn blocks(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let places = self.places.iter().map(|at| at * self.block as u64);
        places.zip(self.data.chunks(self.block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_gets_only_the_network_it_asks_for() {
        let net = |hosts: &[&str], ports: &[&str]| {
            let settings = Settings {
                allow_hosts: hosts.iter().map(|h| h.to_string()).collect(),
                publish: ports.iter().map(|p| p.to_string()).collect(),
                ..Settings::default()
            };
            let net = settings.vm_config().unwrap().net;
            (net.enabled, net.deny_all_egress, net.allow_hosts)
        };
        let none = Vec::new;
        assert_eq!(net(&[], &[]), (false, false, none()));
        assert_eq!(net(&[], &["8080:80"]), (true, true, none()));
        assert_eq!(net(&["a.org"], &[]), (true, false, vec!["a.org".into()]));
        let both = net(&["a.org"], &["8080:80"]);
        assert_eq!(both, (true, false, vec!["a.org".into()]));
        assert_eq!(net(&["a.org", ALL_HOSTS], &[]), (true, false, none()));
    }
}

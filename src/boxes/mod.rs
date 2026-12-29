//! Boxes: a Linux with all that was done in it, in one qcow2 file. It has three parts: how the box
//! starts, the Linux it was made from, which stays as it is, and a file system with all changes.

pub(crate) mod backup;
pub(crate) mod control;
mod overlay;
mod parts;
pub(crate) mod paused;
mod qcow2;
pub mod running;
mod s3;
pub(crate) mod session;

pub use backup::{Backup, Sent, Watch, iso};
pub use control::RunInfo;
pub use paused::PauseInfo;
pub use qcow2::{Snapshot, is_one};

use crate::error::{ErrorKind, known, outside};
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
#[non_exhaustive]
pub struct Settings {
    /// How the box is made, for later versions of this program. The first ones did not say it.
    #[serde(default = "format")]
    pub(crate) format: u32,
    /// Memory in MiB, 48 to 2048, if not 1024.
    #[serde(default)]
    pub mem: Option<u32>,
    /// Processors, if not 4.
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Hosts it can connect to, with those under them, or [`ALL_HOSTS`].
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Ports of this computer that lead into the box, as `8080:80`.
    #[serde(default)]
    pub publish: Vec<String>,
    /// Variables all commands get that are not given others.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Who runs the commands that do not say it, if not `user`, or root where there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Where commands run that do not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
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
            env: BTreeMap::new(),
            user: None,
            workdir: None,
        }
    }
}

impl Settings {
    /// A VM with these, that has no disks of a box yet.
    pub(crate) fn vm_config(&self) -> Result<VmConfig> {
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

/// The file of a box that does not run. Nobody else has it until this is dropped.
pub struct Open {
    disk: Arc<Qcow2>,
    id: String,
    settings_at: u64,
    /// For the VM.
    pub(crate) disks: Disks,
    /// How it starts. What is changed here counts after [`save`](Self::save).
    pub settings: Settings,
    /// Of the guest, if it was paused.
    pub(crate) memory: Arc<paused::Memory>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Makes a box at `path` that has the Linux of this executable, and room for `size` bytes. Its
/// file has only what is used of them. The command makes them with 32 GiB.
pub fn create(path: &Path, size: u64, settings: &Settings) -> crate::Result<()> {
    outside(|| make(path, size, settings))
}

fn make(path: &Path, size: u64, settings: &Settings) -> Result<()> {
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
    grant(&hex(&id), |_| settings.wants())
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

/// What a box is doing.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum State {
    /// Nothing.
    Stopped,
    /// It runs, in this process or another one of the same user.
    Running(RunInfo),
    /// It was doing something, which can go on.
    Paused(PauseInfo),
    /// Something else has its file: a [`Machine`](crate::Machine), a snapshot or a backup, or
    /// another user.
    Busy,
}

/// What the box at `path` is doing.
pub fn state(path: &Path) -> crate::Result<State> {
    outside(|| {
        if let Some(info) = control::status(path)? {
            return Ok(State::Running(info));
        }
        if qcow2::is_busy(path)? {
            return Ok(State::Busy);
        }
        let memory = paused::Memory::new(Arc::new(Qcow2::open(path, false)?));
        Ok(memory.info()?.map_or(State::Stopped, State::Paused))
    })
}

/// Tries it until the box at `path` runs. One whose file is in use may be about to.
fn when_it_runs(path: &Path, ask: impl Fn() -> Result<bool>) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(3);
    while !ask()? {
        let path_shown = path.display();
        if !qcow2::is_busy(path)? {
            let why = format!("{path_shown} is not running");
            return Err(known(ErrorKind::NotRunning, why));
        }
        if Instant::now() > end {
            let why = format!("{path_shown} is in use, but not by a run of yours");
            return Err(known(ErrorKind::Busy, why));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Keeps the box that runs at `path` as it is now, with its memory, in its file, and ends its run.
/// [`Plan::resume`](running::Plan::resume) lets it go on, also on another computer.
pub fn pause(path: &Path) -> crate::Result<()> {
    outside(|| when_it_runs(path, || control::pause(path)))
}

/// Ends the box that runs at `path`: its commands are asked to, and get `grace` for it. Its file
/// is free when this returns.
pub fn stop(path: &Path, grace: Duration) -> crate::Result<()> {
    outside(|| when_it_runs(path, || control::stop(path, grace)))
}

/// Puts a copy of the box at `path` under `place`, a folder or `s3://BUCKET/PATH`, into a folder
/// with its name, and deletes all but the last `keep` copies of it there.
pub fn backup(path: &Path, place: &str, keep: Option<usize>, watch: &Watch) -> crate::Result<Sent> {
    outside(|| backup::make(path, place, keep, watch))
}

/// The backups at `place`, the oldest first.
pub fn backups(place: &str) -> crate::Result<Vec<Backup>> {
    outside(|| backup::list(place))
}

/// Gets the backup `from`, or the newest one if that is where those of a box are, and says where
/// it is now: at `to`, or in the current folder.
pub fn fetch(from: &str, to: Option<PathBuf>, watch: &Watch) -> crate::Result<PathBuf> {
    outside(|| backup::fetch(from, to, watch))
}

impl Open {
    /// Opens it. Its settings can be changed, and it can run.
    pub fn new(path: &Path) -> crate::Result<Self> {
        outside(|| Self::with(path, Qcow2::open(path, true)?))
    }

    /// What it was doing when it was paused, if it was.
    pub fn paused(&self) -> crate::Result<Option<PauseInfo>> {
        outside(|| self.memory.info())
    }

    /// Opens it for a run whose changes are forgotten. Many can have it so at the same time.
    pub(crate) fn temporary(path: &Path) -> Result<Self> {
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
    pub fn save(&self) -> crate::Result<()> {
        outside(|| {
            write_settings(&self.disk, self.settings_at, &self.settings)?;
            grant(&self.id, |_| self.settings.wants())
        })
    }

    /// The user of this computer wants it to have what `settings` ask for, too.
    pub fn trust(&self, settings: &Settings) -> crate::Result<()> {
        outside(|| {
            grant(&self.id, |mut all| {
                for want in settings.wants() {
                    if !all.contains(&want) {
                        all.push(want);
                    }
                }
                all
            })
        })
    }

    /// What `settings` ask for that the user of this computer did not allow yet. Whoever made a
    /// box elsewhere, or a guest that could write to its file, may have put anything into it, so
    /// `trust` is to be called only after they did.
    pub fn not_allowed(&self, settings: &Settings) -> crate::Result<Vec<String>> {
        let granted = outside(grants)?.remove(&self.id).unwrap_or_default();
        let mut wants = settings.wants();
        wants.retain(|want| !granted.contains(want));
        Ok(wants)
    }

    /// The snapshots, the oldest first.
    pub fn snapshots(&self) -> Vec<Snapshot> {
        self.disk.snapshots()
    }

    /// Keeps what it is now under this name.
    pub fn snapshot(&self, name: &str) -> crate::Result<()> {
        outside(|| {
            if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
                bail!("a snapshot needs a name of up to 100 letters");
            }
            if self.snapshots().iter().any(|s| s.name == name) {
                bail!("there is a snapshot {name} already");
            }
            self.disk.snapshot(name)?;
            Ok(())
        })
    }

    fn find(&self, name: &str) -> Result<String> {
        match self.snapshots().into_iter().rfind(|s| s.name == name) {
            Some(snapshot) => Ok(snapshot.id),
            None => bail!("there is no snapshot {name:?}"),
        }
    }

    /// Forgets the snapshot, and frees what only that had.
    pub fn delete_snapshot(&self, name: &str) -> crate::Result<()> {
        outside(|| self.disk.delete(&self.find(name)?))
    }

    /// Makes the box what it was, but for its settings: what it may do now is not for its past to
    /// say. What it is now becomes the snapshot [`BEFORE_RESTORE`], in place of the last one.
    pub fn restore(&self, name: &str) -> crate::Result<()> {
        outside(|| self.go_back(name))
    }

    fn go_back(&self, name: &str) -> Result<()> {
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

    /// Makes sure that all of it is in the file. Without it, the file is still a whole one, maybe
    /// without the last changes.
    pub fn close(&self) -> crate::Result<()> {
        outside(|| self.disk.close())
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

/// Changes what the box `id` is allowed.
fn grant(id: &str, change: impl FnOnce(Vec<String>) -> Vec<String>) -> Result<()> {
    let path = grants_file()?;
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    // One at a time, or what others allow meanwhile would be lost.
    let mut options = std::fs::File::options();
    // Not made empty, which Windows may refuse while another has it.
    let options = options.write(true).create(true).truncate(false);
    let one = options.open(path.with_extension("lock"))?;
    one.lock()?;
    let mut all = grants()?;
    let before = all.remove(id).unwrap_or_default();
    let wanted = change(before.clone());
    if wanted == before {
        return Ok(());
    }
    all.insert(id.into(), wanted);
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec_pretty(&all)?)?;
    put_in_place(file, &path)
}

/// Puts a finished file in the place of another. Windows refuses to do that while anything else
/// has either of them open, a scanner reading what was just written most often, so it is asked
/// again for a moment. Whoever comes here holds the lock, so the waiting keeps nobody else out.
fn put_in_place(mut file: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    const STEP: Duration = Duration::from_millis(20);
    let mut waited = Duration::ZERO;
    loop {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) => {
                // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION: another handle, not our doing.
                let held = matches!(e.error.raw_os_error(), Some(5) | Some(32));
                if !cfg!(windows) || !held || waited >= Duration::from_secs(2) {
                    return Err(e.error.into());
                }
                file = e.file;
            }
        }
        std::thread::sleep(STEP);
        waited += STEP;
    }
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
        // Others may read it at the same time, so that it cannot have a position.
        qcow2::read_or_zeros(&self.file, dst, off)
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

    /// What the CI met on Windows: the rename refused while another handle was on the file. Made
    /// here on purpose, as the race itself comes and goes.
    #[cfg(windows)]
    #[test]
    fn a_file_goes_into_place_once_the_other_handle_is_gone() {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ and no FILE_SHARE_DELETE, so the file cannot be replaced meanwhile.
        const READ_ONLY_SHARE: u32 = 1;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allowed-network.json");
        std::fs::write(&path, b"{}").unwrap();
        let hold = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(READ_ONLY_SHARE)
                .open(&path)
                .unwrap()
        };
        let written = |text: &[u8]| {
            let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            file.write_all(text).unwrap();
            file
        };

        // Held for good, nothing gets there, and this is the error that was reported.
        let held = hold();
        let refused = written(b"{}").persist(&path).unwrap_err();
        assert!(
            matches!(refused.error.raw_os_error(), Some(5) | Some(32)),
            "{:?}",
            refused.error
        );
        drop(held);

        // Held for a while, the asking again is what gets it there.
        let held = hold();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        put_in_place(written(br#"{"one":["example.org"]}"#), &path)
            .expect("it waits for the other handle to go");
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"one":["example.org"]}"#);
    }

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

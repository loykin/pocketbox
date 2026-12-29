//! What a mount of the guest has open, for a guest that goes on in another process.

use super::*;

/// The numbers a guest that came from elsewhere knows files by: it takes one with another number
/// for another file.
#[derive(Default)]
pub(super) struct Inodes {
    /// By the number the host has.
    known: HashMap<u64, u64>,
    /// Keeps the others apart from those, if it is not 0.
    salt: u64,
}

impl Inodes {
    fn get(&self, host: u64) -> u64 {
        match self.known.get(&host) {
            Some(known) => *known,
            None if self.salt == 0 => host,
            None => {
                let mixed = (host ^ self.salt).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                (mixed ^ mixed >> 32) | 2
            }
        }
    }
}

thread_local! {
    /// Those of the mount this thread serves.
    static INODES: std::cell::RefCell<Option<Arc<Inodes>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn known_ino(host: u64) -> u64 {
    INODES.with_borrow(|inodes| inodes.as_ref().map_or(host, |i| i.get(host)))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedFid {
    fid: u32,
    path: String,
    /// The number the guest knows, or 0 if the file is gone.
    ino: u64,
    is_dir: bool,
    open: bool,
    can_read: bool,
    can_write: bool,
    write_approved: bool,
    invalidated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedMount {
    pub(crate) port: u32,
    pub(crate) guest_path: String,
    /// By which the guest knows it.
    name: String,
    read_only: bool,
    msize: u32,
    fids: Vec<SavedFid>,
}

impl P9Server {
    /// Lets the guest's requests wait, or go on.
    pub(crate) fn hold(&self, hold: bool) {
        self.held.store(hold, Ordering::SeqCst);
    }

    /// The mounts, while they are held. Fails if a request does not get done.
    pub(crate) fn save(&self) -> Result<Vec<SavedMount>> {
        let sessions = self.sessions.lock().unwrap().clone();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut mounts = Vec::new();
        for (port, session) in sessions {
            let Some(session) = session.upgrade() else {
                continue;
            };
            let session = loop {
                if let Ok(session) = session.try_lock() {
                    break session;
                }
                if Instant::now() > deadline {
                    bail!("a request for a mounted folder does not end");
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            let Some(export) = &session.export else {
                continue;
            };
            if export.cow.is_some() {
                bail!("a folder with staged changes cannot be kept");
            }
            let ino = |f: &FidState| {
                let meta = export_entry(&export.root, &f.rel_path).ok()?.metadata();
                Some(session.inodes.get(host_ino(&meta.ok()?, &f.rel_path)))
            };
            let fids = session.fids.iter().map(|(fid, f)| SavedFid {
                fid: *fid,
                path: norm_rel_key(&f.rel_path),
                ino: ino(f).unwrap_or(0),
                is_dir: f.is_dir,
                open: f.file.is_some(),
                can_read: f.can_read,
                can_write: f.can_write,
                write_approved: f.write_approved,
                invalidated: f.invalidated,
            });
            mounts.push(SavedMount {
                port,
                guest_path: export.guest_path.clone(),
                name: export.name.clone(),
                read_only: export.read_only,
                msize: session.msize,
                fids: fids.collect(),
            });
        }
        Ok(mounts)
    }

    /// Goes on with a mount, whose files are now those of `host_dir`: what is not there any more
    /// is gone for the guest, too.
    pub(crate) fn restore(
        self: &Arc<Self>,
        stream: VsockStream,
        saved: &SavedMount,
        host_dir: &Path,
        read_only: bool,
    ) -> Result<()> {
        let read_only = read_only || saved.read_only;
        let export = self.add_export(host_dir, &saved.guest_path, read_only)?;
        let export = {
            let mut exports = self.exports.lock().unwrap();
            exports.remove(&export.name);
            let export = Arc::new(ExportSpec {
                name: saved.name.clone(),
                ..(*export).clone()
            });
            export.attach_claimed.store(true, Ordering::Release);
            exports.insert(saved.name.clone(), export.clone());
            export
        };
        let mut session = P9ConnSession {
            open_files: self.open_files.clone(),
            held_files: self.held_files.clone(),
            msize: saved.msize.clamp(4096, DEFAULT_MSIZE),
            export: Some(export.clone()),
            fids: Fids::default(),
            monitor: self.monitor.clone(),
            inodes: Arc::default(),
        };
        let mut inodes = Inodes::default();
        for f in &saved.fids {
            let valid = f.path.is_empty() || valid_overlay_path(&f.path);
            let rel_path = if valid {
                rel_from_key(&f.path)
            } else {
                PathBuf::new()
            };
            if valid
                && f.ino != 0
                && let Ok(path) = export_entry(&export.root, &rel_path)
                && let Ok(meta) = path.metadata()
                && host_ino(&meta, &rel_path) != f.ino
            {
                inodes.known.insert(host_ino(&meta, &rel_path), f.ino);
                if f.path.is_empty() {
                    let mut salt = [0; 8];
                    crate::sandbox::fill_random(&mut salt);
                    inodes.salt = u64::from_le_bytes(salt) | 1;
                }
            }
            let can_write = f.can_write && !read_only;
            let mut file = None;
            if valid && f.open && (f.can_read || can_write) {
                let mut options = OpenOptions::new();
                options.read(f.can_read).write(can_write);
                configure_open_options(&mut options, None);
                file = export_entry(&export.root, &rel_path)
                    .and_then(|path| session.open_fid_file(&options, &path))
                    .ok()
                    .filter(|file| file.metadata().is_ok_and(|m| m.is_file()));
            }
            let Some(held) = self.held_files.acquire(MAX_FIDS) else {
                break;
            };
            let state = FidState {
                rel_path: rel_path.into(),
                is_dir: f.is_dir,
                cow_open: false,
                can_read: f.can_read,
                can_write,
                invalidated: f.invalidated || !valid || f.open && file.is_none(),
                file,
                dir_entries: None,
                write_approved: f.write_approved && !read_only,
                _held: held,
            };
            session.fids.insert(f.fid, state);
        }
        let inodes = Arc::new(inodes);
        session.inodes = inodes.clone();
        let server = self.clone();
        std::thread::Builder::new()
            .name("vsock-9p-resumed".into())
            .spawn(move || {
                INODES.set(Some(inodes));
                server.serve(stream, Arc::new(Mutex::new(session)), None)
            })?;
        Ok(())
    }
}

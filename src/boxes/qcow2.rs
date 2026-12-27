//! A disk in a qcow2 file, as its specification has it (docs/interop/qcow2 of QEMU): version 3,
//! clusters of 64 KiB, and nothing optional, so any program for such files can read ours.
//!
//! While it is open the file is marked dirty, and what counts the uses of its clusters is not kept
//! up: it is written when the file is closed. After a crash it is found out anew from the tables
//! that say where the data is, which the specification provides for. Those are always written after
//! what they point to.
//!
//! A snapshot is a copy of the first table. What it leads to is never written again as long as the
//! snapshot is there: the disk gets a new place for a cluster when it is written, and a new
//! second-level table with it.

use std::collections::{HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::{Mutex, RwLock};
use std::time::SystemTime;
use unkernel_rs::embedded::Image;
use wasmtime::{Result, bail, format_err};

const MAGIC: &[u8; 4] = b"QFI\xfb";
const BITS: u32 = 16;
const CLUSTER: u64 = 1 << BITS;
/// Entries of a table that is a cluster.
const ENTRIES: u64 = CLUSTER / 8;
/// What a second-level table covers.
const SPAN: u64 = CLUSTER * ENTRIES;
/// Clusters that a block of 16-bit counts covers.
const COUNTS: u64 = CLUSTER / 2;
const HEADER: usize = 104;
const MAX_SIZE: u64 = 8 << 40;

/// How many tables there can be for what is after the end of the disk: for 4 GiB.
const AFTER: u64 = 8;

const MAX_SNAPSHOTS: usize = 1000;
/// An entry of the list of snapshots, without its names.
const SNAPSHOT: usize = 56;

/// Nothing else leads there, so it can be written.
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const ZERO: u64 = 1;
const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
const DIRTY: u64 = 1;

/// Whether the file at `path` says it is one.
pub fn is_one(path: &Path) -> bool {
    let mut magic = [0; 4];
    File::open(path).is_ok_and(|mut f| io::Read::read_exact(&mut f, &mut magic).is_ok())
        && magic == *MAGIC
}

struct Table {
    /// Where it is in the file.
    at: u64,
    /// No snapshot has it.
    own: bool,
    entries: Box<[u64]>,
}

#[derive(Clone)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub made: SystemTime,
    l1_at: u64,
}

struct State {
    l1_at: u64,
    tables: Vec<Option<Table>>,
    snapshots: Vec<Snapshot>,
    /// What snapshots use, and how often.
    shared: HashMap<u64, u16>,
    /// Clusters of the disk whose new place has a copy of what was there. The table in the file
    /// says so only after the copy is certain to be there: until then the old place counts.
    moved: HashSet<u64>,
    free: Vec<u64>,
    /// Not used any more, but maybe still in the tables on the disk: free after the next flush.
    freed: Vec<u64>,
    /// The first cluster that was never used.
    end: u64,
    header: [u8; HEADER],
    /// How many the list of snapshots takes.
    list_clusters: u64,
}

pub struct Qcow2 {
    file: File,
    size: u64,
    writable: bool,
    state: RwLock<State>,
    flushing: Mutex<()>,
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

/// Reads what the file has there, and zeros after its end.
pub fn read_or_zeros(file: &File, mut dst: &mut [u8], mut at: u64) -> io::Result<()> {
    while !dst.is_empty() {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, dst, at);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, dst, at);
        match read {
            Ok(0) => {
                dst.fill(0);
                break;
            }
            Ok(n) => {
                dst = &mut dst[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Windows says so where a read starts after the end.
            #[cfg(windows)]
            Err(e) if e.raw_os_error() == Some(38) => {
                dst.fill(0);
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write_all(file: &File, src: &[u8], at: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, src, at);
    #[cfg(windows)]
    {
        let (mut src, mut at) = (src, at);
        while !src.is_empty() {
            let n = std::os::windows::fs::FileExt::seek_write(file, src, at)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            src = &src[n..];
            at += n as u64;
        }
        Ok(())
    }
}

fn read_table(file: &File, at: u64, entries: usize) -> io::Result<Box<[u64]>> {
    let mut bytes = vec![0; entries * 8];
    read_or_zeros(file, &mut bytes, at)?;
    Ok((0..entries).map(|i| be64(&bytes, i * 8)).collect())
}

/// Another process has the file.
#[derive(Debug)]
pub struct Busy(String);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is in use by another run; try again after it", self.0)
    }
}

impl std::error::Error for Busy {}

/// Whether another process has the file.
pub fn is_busy(path: &Path) -> Result<bool> {
    let file = File::options().read(true).write(true).open(path)?;
    let busy = matches!(file.try_lock(), Err(TryLockError::WouldBlock));
    if !busy {
        let _ = file.unlock();
    }
    Ok(busy)
}

fn locked(lock: std::result::Result<(), TryLockError>, path: &Path) -> Result<()> {
    match lock {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => {
            Err(wasmtime::Error::new(Busy(path.display().to_string())))
        }
        Err(TryLockError::Error(e)) => bail!("{}: {e}", path.display()),
    }
}

impl Qcow2 {
    /// Makes an empty one of `size` bytes.
    pub fn create(path: &Path, size: u64) -> Result<Self> {
        if size == 0 || size > MAX_SIZE || !size.is_multiple_of(CLUSTER) {
            bail!("a disk cannot have {size} bytes");
        }
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(path)
            .map_err(|e| format_err!("{}: {e}", path.display()))?;
        locked(file.try_lock(), path)?;
        let tables = size.div_ceil(SPAN) + AFTER;
        let mut header = [0; HEADER];
        header[..4].copy_from_slice(MAGIC);
        for (at, value) in [(4, 3), (20, BITS), (36, tables as u32), (96, 4)] {
            header[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        }
        header[100..104].copy_from_slice(&(HEADER as u32).to_be_bytes());
        for (at, value) in [(24, size), (40, CLUSTER), (72, DIRTY)] {
            header[at..at + 8].copy_from_slice(&u64::to_be_bytes(value));
        }
        write_all(&file, &header, 0)?;
        let end = 1 + (tables * 8).div_ceil(CLUSTER);
        file.set_len(end * CLUSTER)?;
        Ok(Self {
            file,
            size,
            writable: true,
            state: RwLock::new(State {
                l1_at: CLUSTER,
                tables: (0..tables).map(|_| None).collect(),
                snapshots: Vec::new(),
                shared: HashMap::new(),
                moved: HashSet::new(),
                free: Vec::new(),
                freed: Vec::new(),
                end,
                header,
                list_clusters: 0,
            }),
            flushing: Mutex::new(()),
        })
    }

    /// Opens one to read it, while nobody can write to it.
    pub fn open_shared(path: &Path) -> Result<Self> {
        let disk = Self::open(path, false)?;
        locked(disk.file.try_lock_shared(), path)?;
        // It may have been written before that.
        let mut header = [0; HEADER];
        read_or_zeros(&disk.file, &mut header, 0)?;
        *disk.state.write().unwrap() = State::load(&disk.file, header, false)
            .map_err(|e| format_err!("{} {e}", path.display()))?;
        Ok(disk)
    }

    /// Opens one, for this process only if it is to be written.
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        let name = path.display();
        let file = File::options()
            .read(true)
            .write(writable)
            .open(path)
            .map_err(|e| format_err!("{name}: {e}"))?;
        if writable {
            locked(file.try_lock(), path)?;
        }
        let mut header = [0; HEADER];
        read_or_zeros(&file, &mut header, 0)?;
        if &header[..4] != MAGIC {
            bail!("{name} is not a qcow2 file");
        }
        let state = State::load(&file, header, writable).map_err(|e| format_err!("{name} {e}"))?;
        let disk = Self {
            file,
            size: be64(&header, 24),
            writable,
            state: RwLock::new(state),
            flushing: Mutex::new(()),
        };
        if writable {
            let state = &mut *disk.state.write().unwrap();
            // What a crash left after the end would not read as zeros.
            if disk.file.metadata()?.len() > state.end * CLUSTER {
                disk.file.set_len(state.end * CLUSTER)?;
            }
            state.header[72..80].copy_from_slice(&DIRTY.to_be_bytes());
            // Features that others keep up, and we would not.
            state.header[88..96].fill(0);
            write_all(&disk.file, &state.header, 0)?;
            disk.file.sync_data()?;
        }
        Ok(disk)
    }

    pub fn snapshots(&self) -> Vec<Snapshot> {
        self.state.read().unwrap().snapshots.clone()
    }

    /// Keeps the disk as it is now under a name, and gives the id of that.
    pub fn snapshot(&self, name: &str) -> Result<String> {
        self.flush()?;
        let state = &mut *self.state.write().unwrap();
        if state.snapshots.len() == MAX_SNAPSHOTS {
            bail!("it has {MAX_SNAPSHOTS} snapshots already");
        }
        let l1: Vec<u64> = state
            .tables
            .iter()
            .map(|t| t.as_ref().map_or(0, |t| t.at))
            .collect();
        let ids = state.snapshots.iter().filter_map(|s| s.id.parse().ok());
        let id = (ids.max().unwrap_or(0u64) + 1).to_string();
        let mut list = state.snapshots.clone();
        list.push(Snapshot {
            id: id.clone(),
            name: name.into(),
            made: SystemTime::now(),
            l1_at: self.write_l1(state, &l1)?,
        });
        self.switch(state, &list, state.l1_at)?;
        Ok(id)
    }

    /// Makes the disk what it was. The snapshot stays.
    pub fn restore(&self, id: &str) -> Result<()> {
        self.flush()?;
        let state = &mut *self.state.write().unwrap();
        let Some(snapshot) = state.snapshots.iter().find(|s| s.id == id) else {
            bail!("there is no such snapshot");
        };
        let l1 = read_table(&self.file, snapshot.l1_at, state.tables.len())?;
        // Now it is still possible to stay with what is there.
        read_tables(&self.file, &l1, &mut HashSet::from([0]))?;
        let l1_at = self.write_l1(state, &l1)?;
        self.switch(state, &state.snapshots.clone(), l1_at)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.flush()?;
        let state = &mut *self.state.write().unwrap();
        let mut list = state.snapshots.clone();
        list.retain(|s| s.id != id);
        self.switch(state, &list, state.l1_at)
    }

    fn write_l1(&self, state: &mut State, l1: &[u64]) -> io::Result<u64> {
        let bytes: Vec<u8> = l1.iter().flat_map(|e| (e & OFFSET).to_be_bytes()).collect();
        self.write_run(state, bytes)
    }

    /// Writes this to clusters nothing uses.
    fn write_run(&self, state: &mut State, mut bytes: Vec<u8>) -> io::Result<u64> {
        bytes.resize(bytes.len().next_multiple_of(CLUSTER as usize), 0);
        let count = bytes.len() as u64 / CLUSTER;
        let at = if count == 1 {
            self.new_cluster(state, false)?
        } else {
            state.end += count;
            (state.end - count) * CLUSTER
        };
        write_all(&self.file, &bytes, at)?;
        Ok(at)
    }

    /// Changes which snapshots there are and what the disk is, at once: by the header.
    fn switch(&self, state: &mut State, list: &[Snapshot], l1_at: u64) -> Result<()> {
        let mut bytes = Vec::new();
        for s in list {
            let made = s.made.duration_since(SystemTime::UNIX_EPOCH);
            let made = made.unwrap_or_default();
            let mut entry = [0; SNAPSHOT];
            entry[..8].copy_from_slice(&s.l1_at.to_be_bytes());
            entry[8..12].copy_from_slice(&(state.tables.len() as u32).to_be_bytes());
            entry[12..14].copy_from_slice(&(s.id.len() as u16).to_be_bytes());
            entry[14..16].copy_from_slice(&(s.name.len() as u16).to_be_bytes());
            entry[16..20].copy_from_slice(&(made.as_secs() as u32).to_be_bytes());
            entry[20..24].copy_from_slice(&made.subsec_nanos().to_be_bytes());
            entry[36..40].copy_from_slice(&16u32.to_be_bytes());
            entry[48..56].copy_from_slice(&self.size.to_be_bytes());
            bytes.extend(entry);
            bytes.extend(s.id.as_bytes());
            bytes.extend(s.name.as_bytes());
            bytes.resize(bytes.len().next_multiple_of(8), 0);
        }
        let at = if list.is_empty() {
            0
        } else {
            self.write_run(state, bytes)?
        };
        self.file.sync_data()?;
        let mut header = state.header;
        header[36..40].copy_from_slice(&(state.tables.len() as u32).to_be_bytes());
        header[40..48].copy_from_slice(&l1_at.to_be_bytes());
        header[60..64].copy_from_slice(&(list.len() as u32).to_be_bytes());
        header[64..72].copy_from_slice(&at.to_be_bytes());
        write_all(&self.file, &header, 0)?;
        self.file.sync_data()?;
        *state = State::load(&self.file, header, true)?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Whether this is on the disk.
    fn inside(&self, off: u64, len: u64) -> io::Result<()> {
        match off.checked_add(len) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outside the disk",
            )),
        }
    }

    /// The first byte a table after those of the disk leads to, and the end of what they can.
    fn after(&self) -> (u64, u64) {
        let start = self.size.next_multiple_of(SPAN);
        let end = self.state.read().unwrap().tables.len() as u64 * SPAN;
        (start, end)
    }

    /// Makes sure that there can be something after the end of the disk.
    pub fn reserve_after(&self) -> Result<()> {
        let tables = self.size.div_ceil(SPAN) + AFTER;
        self.flush()?;
        let state = &mut *self.state.write().unwrap();
        let old = state.tables.len() as u64;
        if old >= tables {
            return Ok(());
        }
        // The first tables have whole clusters, and room in the last one.
        let clusters = |tables: u64| (tables * 8).div_ceil(CLUSTER);
        if clusters(old) != clusters(tables) {
            bail!("its disk is too large for that");
        }
        let zeros = vec![0; ((tables - old) * 8) as usize];
        for l1 in [state.l1_at]
            .into_iter()
            .chain(state.snapshots.iter().map(|s| s.l1_at))
        {
            write_all(&self.file, &zeros, l1 + old * 8)?;
        }
        state.tables.resize_with(tables as usize, || None);
        self.switch(state, &state.snapshots.clone(), state.l1_at)
    }

    /// Whether there may be something after the end of the disk.
    pub fn has_after(&self) -> bool {
        let first = self.size.div_ceil(SPAN) as usize;
        let state = self.state.read().unwrap();
        state.tables[first..]
            .iter()
            .flatten()
            .any(|table| table.entries.iter().any(|e| *e != 0))
    }

    pub fn read_after(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        let (start, end) = self.after();
        dst.fill(0);
        let count = (end.saturating_sub(start).saturating_sub(off)).min(dst.len() as u64);
        self.read_places(&mut dst[..count as usize], start + off)
    }

    pub fn write_after(&self, src: &[u8], off: u64) -> io::Result<()> {
        let (start, end) = self.after();
        if start + off + src.len() as u64 > end {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.write_places(src, start + off)
    }

    /// Forgets the first bytes of it, or with 0 all.
    pub fn drop_after(&self, len: u64) -> io::Result<()> {
        let (start, end) = self.after();
        let len = if len == 0 { end - start } else { len };
        self.drop_range(start, len, |_, _| Ok(()))
    }

    /// Calls `each` with the parts of a range that are in one cluster: which, where in it, and
    /// which bytes of the range.
    fn parts(
        &self,
        off: u64,
        len: usize,
        mut each: impl FnMut(u64, u64, std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut done = 0;
        while done < len {
            let at = off + done as u64;
            let count = (len - done).min((CLUSTER - at % CLUSTER) as usize);
            each(at / CLUSTER, at % CLUSTER, done..done + count)?;
            done += count;
        }
        Ok(())
    }

    /// Writes a part of a cluster that has no place of its own in the file yet.
    fn write_new(&self, cluster: u64, at: u64, src: &[u8]) -> io::Result<()> {
        let state = &mut *self.state.write().unwrap();
        // Another processor may have been faster.
        if let Some(place) = state.own_place(cluster) {
            return write_all(&self.file, src, place + at);
        }
        let (i, j) = ((cluster / ENTRIES) as usize, cluster % ENTRIES);
        self.own_table(state, i)?;
        let old = state.place(cluster);
        let whole = src.len() as u64 == CLUSTER;
        let place = self.new_cluster(state, !whole && old.is_none())?;
        match old {
            Some(old) if !whole => {
                let mut all = vec![0; CLUSTER as usize];
                read_or_zeros(&self.file, &mut all, old)?;
                all[at as usize..][..src.len()].copy_from_slice(src);
                write_all(&self.file, &all, place)?;
            }
            _ => write_all(&self.file, src, place + at)?,
        }
        let table = state.tables[i].as_mut().unwrap();
        if old.is_some() {
            state.moved.insert(cluster);
        } else {
            let entry = (place | COPIED).to_be_bytes();
            write_all(&self.file, &entry, table.at + j * 8)?;
        }
        let entry = std::mem::replace(&mut table.entries[j as usize], place | COPIED);
        if entry & COPIED != 0 {
            state.freed.push((entry & OFFSET) / CLUSTER);
        }
        Ok(())
    }

    /// Makes the table one that can be written: a new one, or a copy of the one of a snapshot.
    fn own_table(&self, state: &mut State, i: usize) -> io::Result<()> {
        let entries = match &state.tables[i] {
            Some(table) if table.own => return Ok(()),
            Some(table) => table.entries.clone(),
            None => vec![0; ENTRIES as usize].into(),
        };
        let at = self.new_cluster(state, false)?;
        let bytes: Vec<u8> = entries.iter().flat_map(|e| e.to_be_bytes()).collect();
        write_all(&self.file, &bytes, at)?;
        // It leads to much more than what is being written.
        self.file.sync_data()?;
        let entry = (at | COPIED).to_be_bytes();
        write_all(&self.file, &entry, state.l1_at + i as u64 * 8)?;
        let own = true;
        state.tables[i] = Some(Table { at, own, entries });
        Ok(())
    }

    fn new_cluster(&self, state: &mut State, zeros: bool) -> io::Result<u64> {
        if let Some(cluster) = state.free.pop() {
            if zeros {
                write_all(&self.file, &[0; CLUSTER as usize], cluster * CLUSTER)?;
            }
            return Ok(cluster * CLUSTER);
        }
        state.end += 1;
        Ok((state.end - 1) * CLUSTER)
    }

    fn read_places(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        let state = self.state.read().unwrap();
        self.parts(off, dst.len(), |cluster, at, part| {
            let dst = &mut dst[part];
            match state.place(cluster) {
                Some(place) => read_or_zeros(&self.file, dst, place + at),
                None => {
                    dst.fill(0);
                    Ok(())
                }
            }
        })
    }

    fn write_places(&self, src: &[u8], off: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::ErrorKind::ReadOnlyFilesystem.into());
        }
        self.parts(off, src.len(), |cluster, at, part| {
            {
                // Held during the write, so that the place is not given to other data meanwhile.
                let state = self.state.read().unwrap();
                if let Some(place) = state.own_place(cluster) {
                    return write_all(&self.file, &src[part], place + at);
                }
            }
            self.write_new(cluster, at, &src[part])
        })
    }

    /// Makes the whole clusters of the range read as zeros without a place in the file, and gives
    /// the others to `rest`.
    fn drop_range(
        &self,
        off: u64,
        len: u64,
        mut rest: impl FnMut(u64, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let end = off + len;
        let mut at = off;
        while at < end {
            let count = (end - at).min(CLUSTER - at % CLUSTER);
            if count < CLUSTER {
                rest(at, count)?;
            } else {
                let state = &mut *self.state.write().unwrap();
                let (i, j) = (at / SPAN, at / CLUSTER % ENTRIES);
                let Some(table) = &state.tables[i as usize] else {
                    at = ((i + 1) * SPAN).min(end - end % CLUSTER).max(at + count);
                    continue;
                };
                let old = table.entries[j as usize];
                if old != 0 {
                    self.own_table(state, i as usize)?;
                    let table = state.tables[i as usize].as_mut().unwrap();
                    write_all(&self.file, &[0; 8], table.at + j * 8)?;
                    table.entries[j as usize] = 0;
                    if old & COPIED != 0 {
                        state.freed.push((old & OFFSET) / CLUSTER);
                    }
                }
            }
            at += count;
        }
        Ok(())
    }

    pub fn file(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    /// Finishes the file: what has a place is counted, and the file is not dirty any more.
    pub fn close(&self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.flush()?;
        let state = &mut *self.state.write().unwrap();
        let mut used = state.shared.clone();
        let mut count = |cluster| *used.entry(cluster).or_default() += 1;
        let l1_clusters = (state.tables.len() as u64 * 8).div_ceil(CLUSTER);
        count(0);
        for l1 in [state.l1_at]
            .into_iter()
            .chain(state.snapshots.iter().map(|s| s.l1_at))
        {
            (0..l1_clusters).for_each(|i| count(l1 / CLUSTER + i));
        }
        for table in state.tables.iter().flatten() {
            count(table.at / CLUSTER);
            let places = table.entries.iter().map(|e| e & OFFSET);
            places
                .filter(|at| *at != 0)
                .for_each(|at| count(at / CLUSTER));
        }
        if !state.snapshots.is_empty() {
            let at = be64(&state.header, 64) / CLUSTER;
            (0..state.list_clusters).for_each(|i| count(at + i));
        }
        // The counts go where nothing is and the old ones were not, which count until the header
        // changes: after all else.
        let mut end = state.end;
        let mut places = Vec::new();
        while (places.len() as u64) < 1 + (end.div_ceil(COUNTS)) {
            places.push(state.free.pop().unwrap_or_else(|| {
                end += 1;
                end - 1
            }));
        }
        places.iter().for_each(|place| count(*place));
        let mut table = vec![0; CLUSTER as usize];
        for (i, place) in places[1..].iter().enumerate() {
            let first = i as u64 * COUNTS;
            let counts: Vec<u8> = (first..first + COUNTS)
                .flat_map(|c| used.get(&c).copied().unwrap_or(0).to_be_bytes())
                .collect();
            write_all(&self.file, &counts, place * CLUSTER)?;
            table[i * 8..i * 8 + 8].copy_from_slice(&(place * CLUSTER).to_be_bytes());
        }
        write_all(&self.file, &table, places[0] * CLUSTER)?;
        self.file
            .set_len((used.keys().max().unwrap() + 1) * CLUSTER)?;
        self.file.sync_all()?;
        let header = &mut state.header;
        header[48..56].copy_from_slice(&(places[0] * CLUSTER).to_be_bytes());
        header[56..60].copy_from_slice(&1u32.to_be_bytes());
        header[72..80].fill(0);
        header[96..100].copy_from_slice(&4u32.to_be_bytes());
        write_all(&self.file, header, 0)?;
        self.file.sync_all()?;
        Ok(())
    }
}

impl Drop for Qcow2 {
    fn drop(&mut self) {
        // Closing would do, but a process that is just being started may have the file as well.
        let _ = self.file.unlock();
    }
}

/// Takes a range of the file for one use, if it has none yet.
fn take(used: &mut HashSet<u64>, len: u64, at: u64, bytes: u64, what: &str) -> Result<()> {
    // A crash can have left data for which the file was not made longer yet, but not more.
    if !at.is_multiple_of(CLUSTER) || at > len + (1 << 30) {
        bail!("is damaged: {what}");
    }
    for cluster in at / CLUSTER..(at + bytes).div_ceil(CLUSTER) {
        if !used.insert(cluster) {
            bail!("is damaged: {what}");
        }
    }
    Ok(())
}

/// Reads one second-level table, whose data can be anywhere yet.
fn read_l2(file: &File, len: u64, at: u64) -> Result<Box<[u64]>> {
    if at >= len || !at.is_multiple_of(CLUSTER) {
        bail!("is damaged: table");
    }
    let entries = read_table(file, at, ENTRIES as usize)?;
    if entries.iter().any(|e| e & COMPRESSED != 0) {
        bail!("cannot be used: it is compressed");
    }
    Ok(entries)
}

/// Reads all that a first table leads to, for which there must be no other use.
fn read_tables(file: &File, l1: &[u64], used: &mut HashSet<u64>) -> Result<Vec<Option<Table>>> {
    let len = file.metadata()?.len();
    let mut tables = Vec::new();
    for entry in l1 {
        let at = entry & OFFSET;
        if at == 0 {
            tables.push(None);
            continue;
        }
        let entries = read_l2(file, len, at)?;
        take(used, len, at, CLUSTER, "table")?;
        for entry in entries.iter().filter(|e| *e & OFFSET != 0) {
            take(used, len, entry & OFFSET, CLUSTER, "data")?;
        }
        let own = true;
        tables.push(Some(Table { at, own, entries }));
    }
    Ok(tables)
}

/// Reads the list of snapshots, and how many bytes it has.
fn read_snapshots(file: &File, header: &[u8], len: u64) -> Result<(Vec<Snapshot>, u64)> {
    let (count, at) = (be32(header, 60) as usize, be64(header, 64));
    if count == 0 {
        return Ok((Vec::new(), 0));
    }
    let damaged = || format_err!("is damaged: snapshots");
    if count > MAX_SNAPSHOTS || at >= len {
        return Err(damaged());
    }
    let mut bytes = vec![0; (len - at).min(4 << 20) as usize];
    read_or_zeros(file, &mut bytes, at)?;
    let (mut list, mut next) = (Vec::new(), 0);
    for _ in 0..count {
        let entry = bytes.get(next..next + SNAPSHOT).ok_or_else(damaged)?;
        let sizes = [entry[12..14].to_vec(), entry[14..16].to_vec()];
        let [id, name] = sizes.map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])));
        let extra = be32(entry, 36) as usize;
        if be32(entry, 32) != 0 || extra >= 8 && be64(entry, 40) != 0 {
            bail!("cannot be used: a snapshot has the memory of a machine");
        }
        if be32(entry, 8) != be32(header, 36)
            || extra >= 16 && be64(entry, 48) != be64(header, 24)
            || extra > 1024
        {
            bail!("cannot be used: a snapshot has another size");
        }
        let made = std::time::Duration::from_secs(be32(entry, 16).into());
        let l1_at = be64(entry, 0);
        let names = next + 40 + extra;
        let text = |from: usize, count: usize| -> Result<String> {
            let text = bytes.get(from..from + count).ok_or_else(damaged)?;
            Ok(String::from_utf8_lossy(text).into_owned())
        };
        list.push(Snapshot {
            id: text(names, id)?,
            name: text(names + id, name)?,
            made: SystemTime::UNIX_EPOCH + made,
            l1_at,
        });
        next = (names + id + name).next_multiple_of(8);
    }
    Ok((list, next as u64))
}

impl State {
    /// Finds out from the tables in the file what is where, and corrects there what can be written
    /// in its place.
    fn load(file: &File, header: [u8; HEADER], writable: bool) -> Result<Self> {
        let size = be64(&header, 24);
        let entries = u64::from(be32(&header, 36));
        let l1_at = be64(&header, 40);
        let unsupported = [
            (be32(&header, 4) != 3, "its version is not 3"),
            (be64(&header, 8) != 0, "it needs another file"),
            (be32(&header, 20) != BITS, "its clusters are not of 64 KiB"),
            (be32(&header, 32) != 0, "it is encrypted"),
            (
                be64(&header, 72) & !DIRTY != 0,
                "it is damaged or needs a feature this program does not have",
            ),
        ];
        if let Some((_, why)) = unsupported.iter().find(|(is, _)| *is) {
            bail!("cannot be used: {why}");
        }
        if size == 0
            || size > MAX_SIZE
            || !size.is_multiple_of(512)
            || entries < size.div_ceil(SPAN)
            || entries > MAX_SIZE / SPAN + AFTER
        {
            bail!("is damaged: size");
        }
        let len = file.metadata()?.len();
        let (snapshots, list_bytes) = read_snapshots(file, &header, len)?;
        let mut used = HashSet::from([0]);
        if list_bytes > 0 {
            take(&mut used, len, be64(&header, 64), list_bytes, "snapshots")?;
        }
        let mut l1s = Vec::new();
        for at in [l1_at].into_iter().chain(snapshots.iter().map(|s| s.l1_at)) {
            take(&mut used, len, at, entries * 8, "first table")?;
            if at + entries * 8 > len.next_multiple_of(CLUSTER) {
                bail!("is damaged: first table");
            }
            l1s.push(read_table(file, at, entries as usize)?);
        }
        let own = used.clone();
        let mut tables = read_tables(file, &l1s[0], &mut used)?;

        // Snapshots have most in common, so every table is looked at once.
        let mut uses: HashMap<u64, u16> = HashMap::new();
        for entry in l1s[1..].iter().flatten().filter(|e| *e & OFFSET != 0) {
            *uses.entry(entry & OFFSET).or_default() += 1;
        }
        let mut shared = HashMap::new();
        let all_tables: HashSet<u64> = uses
            .keys()
            .copied()
            .chain(tables.iter().flatten().map(|t| t.at))
            .collect();
        for (&at, &count) in &uses {
            let entries = read_l2(file, len, at)?;
            let data = entries.iter().map(|e| e & OFFSET).filter(|at| *at != 0);
            for (i, place) in [at].into_iter().chain(data).enumerate() {
                if !place.is_multiple_of(CLUSTER)
                    || place > len + (1 << 30)
                    || own.contains(&(place / CLUSTER))
                    || i > 0 && all_tables.contains(&place)
                {
                    bail!("is damaged: snapshot");
                }
                let uses: &mut u16 = shared.entry(place / CLUSTER).or_default();
                *uses = uses
                    .checked_add(count)
                    .ok_or_else(|| format_err!("is damaged: snapshot"))?;
            }
        }
        for (i, table) in tables.iter_mut().enumerate() {
            let Some(table) = table else { continue };
            table.own = !shared.contains_key(&(table.at / CLUSTER));
            let flag = |at: u64| match shared.contains_key(&(at / CLUSTER)) {
                false if at != 0 => COPIED,
                _ => 0,
            };
            let mut wrong = false;
            for entry in &mut table.entries {
                let at = *entry & OFFSET;
                if at != 0 && all_tables.contains(&at) {
                    bail!("is damaged: data");
                }
                let right = *entry & !COPIED | flag(at);
                wrong |= right != std::mem::replace(entry, right);
            }
            if wrong && writable {
                let bytes: Vec<u8> = table.entries.iter().flat_map(|e| e.to_be_bytes()).collect();
                write_all(file, &bytes, table.at)?;
            }
            let right = table.at | flag(table.at);
            if right != l1s[0][i] && writable {
                write_all(file, &right.to_be_bytes(), l1_at + i as u64 * 8)?;
            }
        }
        used.extend(shared.keys());

        // The old counts stay as they are until there are new ones.
        let counts_at = be64(&header, 48);
        if counts_at != 0 && be64(&header, 72) & DIRTY == 0 {
            let clusters = u64::from(be32(&header, 56));
            if clusters > 64 || counts_at > len || counts_at + clusters * CLUSTER > len {
                bail!("is damaged: counts");
            }
            take(&mut used, len, counts_at, clusters * CLUSTER, "counts")?;
            for at in read_table(file, counts_at, (clusters * ENTRIES) as usize)? {
                if at != 0 {
                    take(&mut used, len, at, CLUSTER, "counts")?;
                }
            }
        }
        let end = used.iter().max().unwrap() + 1;
        let mut free: Vec<u64> = (0..end.min(len.div_ceil(CLUSTER)))
            .filter(|c| !used.contains(c))
            .collect();
        free.reverse();
        Ok(Self {
            l1_at,
            tables,
            snapshots,
            shared,
            moved: HashSet::new(),
            free,
            freed: Vec::new(),
            end,
            header,
            list_clusters: list_bytes.div_ceil(CLUSTER),
        })
    }

    /// Where in the file the cluster is, if it can be written there.
    fn own_place(&self, cluster: u64) -> Option<u64> {
        let table = self.tables[(cluster / ENTRIES) as usize].as_ref()?;
        let entry = table.entries[(cluster % ENTRIES) as usize];
        (entry & COPIED != 0 && entry & ZERO == 0).then_some(entry & OFFSET)
    }

    /// Where in the file the cluster is, if it is there.
    fn place(&self, cluster: u64) -> Option<u64> {
        let table = self.tables[(cluster / ENTRIES) as usize].as_ref()?;
        let entry = table.entries[(cluster % ENTRIES) as usize];
        (entry & OFFSET != 0 && entry & ZERO == 0).then_some(entry & OFFSET)
    }
}

impl Image for Qcow2 {
    fn size(&self) -> u64 {
        self.size
    }

    fn writable(&self) -> bool {
        self.writable
    }

    fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        self.inside(off, dst.len() as u64)?;
        self.read_places(dst, off)
    }

    fn write_at(&self, src: &[u8], off: u64) -> io::Result<()> {
        self.inside(off, src.len() as u64)?;
        self.write_places(src, off)
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        let _one = self.flushing.lock().unwrap();
        let (freed, moved) = {
            let state = &mut *self.state.write().unwrap();
            let freed = std::mem::take(&mut state.freed);
            (freed, state.moved.clone())
        };
        self.file.sync_data()?;
        if !moved.is_empty() {
            {
                let state = &mut *self.state.write().unwrap();
                for cluster in moved {
                    let (i, j) = (cluster / ENTRIES, cluster % ENTRIES);
                    let table = state.tables[i as usize].as_ref().unwrap();
                    let entry = table.entries[j as usize].to_be_bytes();
                    write_all(&self.file, &entry, table.at + j * 8)?;
                    state.moved.remove(&cluster);
                }
            }
            self.file.sync_data()?;
        }
        self.state.write().unwrap().free.extend(freed);
        Ok(())
    }

    fn write_zeroes(&self, off: u64, len: u64) -> io::Result<()> {
        self.inside(off, len)?;
        self.drop_range(off, len, |at, count| {
            self.write_at(&vec![0; count as usize], at)
        })
    }

    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        self.inside(off, len)?;
        self.drop_range(off, len, |_, _| Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// The file as another program would check it: by its counts, not by our state.
    fn check(disk: &Qcow2, path: &Path) {
        use std::io::{Read, Seek};
        // Windows lets nobody read a locked file but through what has locked it.
        let (mut file, mut b) = (&disk.file, Vec::new());
        file.rewind().unwrap();
        file.read_to_end(&mut b).unwrap();
        assert_eq!(be64(&b, 72), 0, "dirty");
        let (l1, entries) = (be64(&b, 40) as usize, be32(&b, 36) as usize);
        let counts_at = be64(&b, 48) as usize;
        let clusters = b.len() / CLUSTER as usize;
        let mut uses = vec![0u16; clusters];
        let mut count = |at: u64| uses[(at / CLUSTER) as usize] += 1;
        count(0);
        (0..(entries * 8).div_ceil(CLUSTER as usize))
            .for_each(|i| count(l1 as u64 + i as u64 * CLUSTER));
        count(counts_at as u64);
        let blocks: Vec<u64> = (0..ENTRIES as usize)
            .map(|i| be64(&b, counts_at + i * 8))
            .collect();
        blocks.iter().filter(|b| **b != 0).for_each(|b| count(*b));
        let mut roots = vec![l1];
        let mut at = be64(&b, 64) as usize;
        let list = at;
        for _ in 0..be32(&b, 60) {
            roots.push(be64(&b, at) as usize);
            let names = be32(&b, at + 12);
            at += 40 + be32(&b, at + 36) as usize + (names >> 16) as usize + names as usize % 65536;
            at = at.next_multiple_of(8);
        }
        (0..(at - list).div_ceil(CLUSTER as usize))
            .for_each(|i| count(list as u64 + i as u64 * CLUSTER));
        roots[1..].iter().for_each(|l1| count(*l1 as u64));
        let mut flags = Vec::new();
        for l1 in roots.iter().copied() {
            for i in 0..entries {
                let table = be64(&b, l1 + i * 8);
                if table != 0 {
                    count(table & OFFSET);
                    flags.push((l1, table));
                    for j in 0..ENTRIES as usize {
                        let entry = be64(&b, (table & OFFSET) as usize + j * 8);
                        if entry != 0 {
                            count(entry & OFFSET);
                            flags.push((l1, entry));
                        }
                    }
                }
            }
        }
        for (root, entry) in flags {
            let once = uses[((entry & OFFSET) / CLUSTER) as usize] == 1;
            assert!(root != l1 || (entry & COPIED != 0) == once);
        }
        for (i, uses) in uses.iter().enumerate() {
            let block = blocks[i / COUNTS as usize] as usize;
            let at = block + i % COUNTS as usize * 2;
            assert_eq!(u16::from_be_bytes([b[at], b[at + 1]]), *uses, "cluster {i}");
            assert!(roots.len() > 1 || *uses <= 1);
        }
        // Where there is one of the programs for such files, it has the last word.
        if let Ok(out) = std::process::Command::new("qemu-img")
            .args(["check", "-f", "qcow2"])
            .arg(path)
            .output()
        {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    fn random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn keeps_what_a_plain_disk_would() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        let size = 16 * MIB;
        let mut plain = vec![0u8; size as usize];
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut disk = Qcow2::create(&path, size).unwrap();
        for round in 0..12 {
            for _ in 0..200 {
                let off = random(&mut seed) % (size / 512) * 512;
                let len = (random(&mut seed) % 400 * 512 + 512).min(size - off);
                let range = off as usize..(off + len) as usize;
                match random(&mut seed) % 8 {
                    0 => {
                        disk.write_zeroes(off, len).unwrap();
                        plain[range].fill(0);
                    }
                    1 => {
                        // What is there after it is not said: write it again.
                        disk.discard(off, len).unwrap();
                        disk.write_at(&plain[range], off).unwrap();
                    }
                    2 => disk.flush().unwrap(),
                    _ => {
                        let fill = random(&mut seed) as u8;
                        plain[range.clone()].fill(fill);
                        disk.write_at(&plain[range], off).unwrap();
                    }
                }
            }
            let mut all = vec![1; size as usize];
            disk.read_at(&mut all, 0).unwrap();
            assert!(all == plain, "round {round}");
            // Every other time as if the program had been killed.
            if round % 2 == 0 {
                disk.close().unwrap();
                check(&disk, &path);
            } else {
                disk.flush().unwrap();
            }
            drop(disk);
            disk = Qcow2::open(&path, true).unwrap();
            disk.read_at(&mut all, 0).unwrap();
            assert!(all == plain, "round {round}, opened again");
        }
        disk.write_zeroes(0, size).unwrap();
        disk.close().unwrap();
        check(&disk, &path);
        drop(disk);
        // Emptied, it gets small again.
        let disk = Qcow2::open(&path, true).unwrap();
        disk.close().unwrap();
        check(&disk, &path);
        assert!(std::fs::metadata(&path).unwrap().len() < MIB);
    }

    #[test]
    fn has_room_after_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        let disk = Qcow2::create(&path, 8 * MIB).unwrap();
        disk.write_at(&[1; 4096], 8 * MIB - 4096).unwrap();
        let mut some = vec![7; 4096];
        disk.read_after(&mut some, 0).unwrap();
        assert!(!disk.has_after() && some == [0; 4096]);
        disk.reserve_after().unwrap();
        let after: Vec<u8> = (0..3 * MIB).map(|i| (i % 251) as u8).collect();
        disk.write_after(&after, 0).unwrap();
        disk.write_after(&after, SPAN).unwrap();
        // The disk itself ends where it did.
        assert_eq!(disk.size(), 8 * MIB);
        assert!(disk.write_at(&some, 8 * MIB).is_err());
        let id = disk.snapshot("one").unwrap();
        disk.drop_after(CLUSTER).unwrap();
        let mut all = vec![1; after.len()];
        disk.read_after(&mut all, 0).unwrap();
        let first = CLUSTER as usize;
        assert!(all[..first].iter().all(|b| *b == 0) && all[first..] == after[first..]);
        disk.drop_after(0).unwrap();
        assert!(!disk.has_after());
        disk.close().unwrap();
        check(&disk, &path);
        drop(disk);
        // The snapshot has it as well.
        let disk = Qcow2::open(&path, true).unwrap();
        disk.restore(&id).unwrap();
        for at in [0, SPAN] {
            disk.read_after(&mut all, at).unwrap();
            assert!(all == after);
        }
        disk.read_at(&mut some, 8 * MIB - 4096).unwrap();
        assert!(some == [1; 4096]);
        disk.close().unwrap();
        check(&disk, &path);
    }

    #[test]
    fn snapshots_stay_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        // More than one table, written in a few places.
        let size = SPAN + 8 * MIB;
        let areas = [0, SPAN - 2 * MIB, SPAN + 4 * MIB];
        let look = |disk: &Qcow2| {
            let mut all = vec![1; 3 * 4 * MIB as usize];
            for (part, at) in all.chunks_mut(4 * MIB as usize).zip(areas) {
                disk.read_at(part, at).unwrap();
            }
            all
        };
        let mut seed = 0x1234_5678_9abc_def1;
        let mut disk = Qcow2::create(&path, size).unwrap();
        let mut plain = look(&disk);
        let mut kept: Vec<(String, Vec<u8>)> = Vec::new();
        for round in 0..60 {
            for _ in 0..40 {
                let area = random(&mut seed) as usize % 3;
                let off = random(&mut seed) % (4 * MIB / 512) * 512;
                let len = (random(&mut seed) % 300 * 512 + 512).min(4 * MIB - off);
                let range = area * 4 * MIB as usize + off as usize;
                let range = range..range + len as usize;
                let off = areas[area] + off;
                match random(&mut seed) % 8 {
                    0 => {
                        disk.write_zeroes(off, len).unwrap();
                        plain[range].fill(0);
                    }
                    1 => disk.flush().unwrap(),
                    _ => {
                        plain[range.clone()].fill(random(&mut seed) as u8);
                        disk.write_at(&plain[range], off).unwrap();
                    }
                }
            }
            match random(&mut seed) % 5 {
                0 | 1 => kept.push((disk.snapshot("one").unwrap(), plain.clone())),
                2 if !kept.is_empty() => {
                    let i = random(&mut seed) as usize % kept.len();
                    disk.restore(&kept[i].0).unwrap();
                    plain.clone_from(&kept[i].1);
                }
                3 if !kept.is_empty() => {
                    let (id, _) = kept.remove(random(&mut seed) as usize % kept.len());
                    disk.delete(&id).unwrap();
                }
                _ => {}
            }
            assert!(look(&disk) == plain, "round {round}");
            if round % 3 == 0 {
                disk.close().unwrap();
                check(&disk, &path);
            } else {
                disk.flush().unwrap();
            }
            if round % 3 < 2 {
                drop(disk);
                disk = Qcow2::open(&path, true).unwrap();
                assert!(look(&disk) == plain, "round {round}, opened again");
            }
        }
        assert!(!kept.is_empty());
        for (id, was) in &kept {
            disk.restore(id).unwrap();
            assert!(look(&disk) == *was);
        }
        disk.write_zeroes(0, size).unwrap();
        for (id, _) in &kept {
            disk.delete(id).unwrap();
        }
        disk.close().unwrap();
        check(&disk, &path);
        // What was free is used again: the file does not grow.
        let len = std::fs::metadata(&path).unwrap().len();
        drop(disk);
        let disk = Qcow2::open(&path, true).unwrap();
        disk.write_at(&vec![5; 8 * MIB as usize], 0).unwrap();
        disk.close().unwrap();
        check(&disk, &path);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    }

    #[test]
    fn processors_write_at_the_same_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        let disk = &Qcow2::create(&path, 8 * MIB).unwrap();
        std::thread::scope(|s| {
            for t in 0..8u64 {
                s.spawn(move || {
                    for i in (t..8 * MIB / 4096).step_by(8) {
                        disk.write_at(&[t as u8 + 1; 4096], i * 4096).unwrap();
                        if i % 97 == 0 {
                            disk.flush().unwrap();
                        }
                    }
                });
            }
        });
        let mut all = vec![0; 8 * MIB as usize];
        disk.read_at(&mut all, 0).unwrap();
        for (i, block) in all.chunks(4096).enumerate() {
            assert!(block.iter().all(|b| *b == i as u8 % 8 + 1), "block {i}");
        }
        disk.close().unwrap();
        check(disk, &path);
    }

    #[test]
    fn refuses_what_it_does_not_have_and_what_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        let disk = Qcow2::create(&path, 4 * MIB).unwrap();
        disk.write_at(&[7; 200_000], 0).unwrap();
        let id = disk.snapshot("a").unwrap();
        disk.write_at(&[8; 200_000], 0).unwrap();
        assert!(Qcow2::open(&path, true).is_err_and(|e| e.to_string().contains("in use")));
        disk.close().unwrap();
        drop(disk);
        let good = std::fs::read(&path).unwrap();
        let l1 = be64(&good, 40) as usize;
        let table = (be64(&good, l1) & OFFSET) as usize;
        let list = be64(&good, 64) as usize;
        let old_l1 = be64(&good, list) as usize;
        let old_table = (be64(&good, old_l1) & OFFSET) as usize;
        let first = good[table..table + 8].to_vec();
        let mut far = first.clone();
        far[1] = 0x7f;
        let cases: [(usize, &[u8]); 9] = [
            (0, b"QFX"),
            (7, &[2]),           // version
            (15, &[1]),          // another file it is based on
            (24, &[0xff; 8]),    // size
            (43, &[0xff; 4]),    // first table
            (60, &[0xff]),       // snapshots
            (79, &[4]),          // data in another file
            (table + 8, &first), // two for one place
            (table, &far),       // far outside
        ];
        for (at, bytes) in cases {
            let mut bad = good.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            std::fs::write(&path, bad).unwrap();
            assert!(Qcow2::open(&path, true).is_err(), "{at}");
        }
        // Whatever else is in it, it does not bring the program down.
        let mut seed = 77;
        for round in 0..3000 {
            let mut bad = good.clone();
            for _ in 0..1 + random(&mut seed) % 4 {
                let areas = [
                    0..HEADER,
                    l1..l1 + 64,
                    table..table + 64,
                    list..list + 64,
                    old_l1..old_l1 + 64,
                    old_table..old_table + 64,
                ];
                let area = areas[random(&mut seed) as usize % 6].clone();
                let at = area.start + random(&mut seed) as usize % area.len();
                bad[at] = random(&mut seed) as u8;
            }
            std::fs::write(&path, bad).unwrap();
            // To write takes longer: the disk has to say that it did.
            let writable = round % 10 == 0;
            if let Ok(disk) = Qcow2::open(&path, writable) {
                let mut some = vec![0; 4096];
                let _ = disk.read_at(&mut some, 0);
                if writable {
                    let _ = disk.write_at(&some, 100_000);
                    let _ = disk.restore(&id);
                    let _ = disk.close();
                }
            }
        }
    }
}

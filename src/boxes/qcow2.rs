//! A disk in a qcow2 file, as its specification has it (docs/interop/qcow2 of QEMU): version 3,
//! clusters of 64 KiB, and nothing optional, so any program for such files can read ours.
//!
//! While it is open the file is marked dirty, and what counts the uses of its clusters is not kept
//! up: it is written when the file is closed. After a crash it is found out anew from the tables
//! that say where the data is, which the specification provides for. Those are always written after
//! what they point to.

use std::collections::HashSet;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::{Mutex, RwLock};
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
    entries: Box<[u64]>,
}

struct State {
    tables: Vec<Option<Table>>,
    free: Vec<u64>,
    /// Not used any more, but maybe still in the tables on the disk: free after the next flush.
    freed: Vec<u64>,
    /// The first cluster that was never used.
    end: u64,
    header: [u8; HEADER],
}

pub struct Qcow2 {
    file: File,
    size: u64,
    l1_at: u64,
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
fn read_or_zeros(file: &File, mut dst: &mut [u8], mut at: u64) -> io::Result<()> {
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

fn write_all(file: &File, src: &[u8], at: u64) -> io::Result<()> {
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

fn lock(file: &File, path: &Path) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => {
            bail!(
                "{} is in use by another run; try again after it",
                path.display()
            )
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
        lock(&file, path)?;
        let tables = size.div_ceil(SPAN);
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
            l1_at: CLUSTER,
            writable: true,
            state: RwLock::new(State {
                tables: (0..tables).map(|_| None).collect(),
                free: Vec::new(),
                freed: Vec::new(),
                end,
                header,
            }),
            flushing: Mutex::new(()),
        })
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
            lock(&file, path)?;
        }
        let mut header = [0; HEADER];
        read_or_zeros(&file, &mut header, 0)?;
        if &header[..4] != MAGIC {
            bail!("{name} is not a qcow2 file");
        }
        let size = be64(&header, 24);
        let entries = u64::from(be32(&header, 36));
        let l1_at = be64(&header, 40);
        let unsupported = [
            (be32(&header, 4) != 3, "its version is not 3"),
            (be64(&header, 8) != 0, "it needs another file"),
            (be32(&header, 20) != BITS, "its clusters are not of 64 KiB"),
            (be32(&header, 32) != 0, "it is encrypted"),
            (be32(&header, 60) != 0, "it has snapshots inside"),
            (
                be64(&header, 72) & !DIRTY != 0,
                "it is damaged or needs a feature this program does not have",
            ),
        ];
        if let Some((_, why)) = unsupported.iter().find(|(is, _)| *is) {
            bail!("{name} cannot be used: {why}");
        }
        let damaged = |what: &str| format_err!("{name} is damaged: {what}");
        if size == 0
            || size > MAX_SIZE
            || !size.is_multiple_of(512)
            || entries < size.div_ceil(SPAN)
            || entries > MAX_SIZE / SPAN
        {
            return Err(damaged("size"));
        }
        let len = file.metadata()?.len();
        let mut used = HashSet::from([0]);
        let mut take = |at: u64, bytes: u64, what: &str| -> Result<()> {
            // A crash can have left data for which the file was not made longer yet, but not more.
            if !at.is_multiple_of(CLUSTER) || at > len + (1 << 30) {
                return Err(damaged(what));
            }
            for cluster in at / CLUSTER..(at + bytes).div_ceil(CLUSTER) {
                if !used.insert(cluster) {
                    return Err(damaged(what));
                }
            }
            Ok(())
        };
        take(l1_at, entries * 8, "first table")?;
        if l1_at + entries * 8 > len.next_multiple_of(CLUSTER) {
            return Err(damaged("first table"));
        }
        let mut tables = Vec::new();
        for entry in read_table(&file, l1_at, entries as usize)? {
            let at = entry & OFFSET;
            if at == 0 {
                tables.push(None);
                continue;
            }
            if at >= len {
                return Err(damaged("table after the end"));
            }
            take(at, CLUSTER, "table")?;
            let table = read_table(&file, at, ENTRIES as usize)?;
            for &entry in &table {
                if entry & COMPRESSED != 0 {
                    bail!("{name} cannot be used: it is compressed");
                }
                if entry & OFFSET != 0 {
                    take(entry & OFFSET, CLUSTER, "data")?;
                }
            }
            tables.push(Some(Table { at, entries: table }));
        }
        // The old counts stay as they are until there are new ones.
        let counts_at = be64(&header, 48);
        if counts_at != 0 && be64(&header, 72) & DIRTY == 0 {
            let clusters = u64::from(be32(&header, 56));
            if clusters > 64 || counts_at + clusters * CLUSTER > len {
                return Err(damaged("counts"));
            }
            take(counts_at, clusters * CLUSTER, "counts")?;
            for at in read_table(&file, counts_at, (clusters * ENTRIES) as usize)? {
                if at != 0 {
                    take(at, CLUSTER, "counts")?;
                }
            }
        }
        let end = used.iter().max().unwrap() + 1;
        let mut free: Vec<u64> = (0..end.min(len.div_ceil(CLUSTER)))
            .filter(|c| !used.contains(c))
            .collect();
        free.reverse();
        let disk = Self {
            file,
            size,
            l1_at,
            writable,
            state: RwLock::new(State {
                tables,
                free,
                freed: Vec::new(),
                end,
                header,
            }),
            flushing: Mutex::new(()),
        };
        if writable {
            // What a crash left after the end would not read as zeros.
            if len > end * CLUSTER {
                disk.file.set_len(end * CLUSTER)?;
            }
            let state = &mut *disk.state.write().unwrap();
            state.header[72..80].copy_from_slice(&DIRTY.to_be_bytes());
            // Features that others keep up, and we would not.
            state.header[88..96].fill(0);
            write_all(&disk.file, &state.header, 0)?;
            disk.file.sync_data()?;
        }
        Ok(disk)
    }

    /// Calls `each` with the parts of a range that are in one cluster: which, where in it, and
    /// which bytes of the range.
    fn parts(
        &self,
        off: u64,
        len: usize,
        mut each: impl FnMut(u64, u64, std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        if off
            .checked_add(len as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outside the disk",
            ));
        }
        let mut done = 0;
        while done < len {
            let at = off + done as u64;
            let count = (len - done).min((CLUSTER - at % CLUSTER) as usize);
            each(at / CLUSTER, at % CLUSTER, done..done + count)?;
            done += count;
        }
        Ok(())
    }

    /// Writes a part of a cluster that has no place in the file yet.
    fn write_new(&self, cluster: u64, at: u64, src: &[u8]) -> io::Result<()> {
        let state = &mut *self.state.write().unwrap();
        // Another processor may have been faster.
        if let Some(place) = state.place(cluster) {
            return write_all(&self.file, src, place + at);
        }
        let place = self.new_cluster(state, src.len() as u64 != CLUSTER)?;
        write_all(&self.file, src, place + at)?;
        let (i, j) = (cluster / ENTRIES, cluster % ENTRIES);
        if state.tables[i as usize].is_none() {
            let table = self.new_cluster(state, true)?;
            write_all(
                &self.file,
                &(table | COPIED).to_be_bytes(),
                self.l1_at + i * 8,
            )?;
            state.tables[i as usize] = Some(Table {
                at: table,
                entries: vec![0; ENTRIES as usize].into(),
            });
        }
        let table = state.tables[i as usize].as_mut().unwrap();
        write_all(
            &self.file,
            &(place | COPIED).to_be_bytes(),
            table.at + j * 8,
        )?;
        let old = std::mem::replace(&mut table.entries[j as usize], place | COPIED);
        if old & OFFSET != 0 {
            state.freed.push((old & OFFSET) / CLUSTER);
        }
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

    /// Makes the whole clusters of the range read as zeros without a place in the file, and gives
    /// the others to `rest`.
    fn drop_range(
        &self,
        off: u64,
        len: u64,
        mut rest: impl FnMut(u64, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let end = off
            .checked_add(len)
            .filter(|&end| end <= self.size)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut at = off;
        while at < end {
            let count = (end - at).min(CLUSTER - at % CLUSTER);
            if count < CLUSTER {
                rest(at, count)?;
            } else {
                let state = &mut *self.state.write().unwrap();
                let (i, j) = (at / SPAN, at / CLUSTER % ENTRIES);
                let Some(table) = &mut state.tables[i as usize] else {
                    at = ((i + 1) * SPAN).min(end - end % CLUSTER).max(at + count);
                    continue;
                };
                let old = table.entries[j as usize];
                if old != 0 {
                    write_all(&self.file, &[0; 8], table.at + j * 8)?;
                    table.entries[j as usize] = 0;
                    if old & OFFSET != 0 {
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
        let state = &mut *self.state.write().unwrap();
        let l1 = self.l1_at / CLUSTER;
        let mut used: HashSet<u64> = (l1..l1 + (state.tables.len() as u64 * 8).div_ceil(CLUSTER))
            .chain([0])
            .collect();
        for table in state.tables.iter().flatten() {
            used.insert(table.at / CLUSTER);
            used.extend(
                table
                    .entries
                    .iter()
                    .filter(|e| *e & OFFSET != 0)
                    .map(|e| (e & OFFSET) / CLUSTER),
            );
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
        used.extend(&places);
        let mut table = vec![0; CLUSTER as usize];
        for (i, place) in places[1..].iter().enumerate() {
            let first = i as u64 * COUNTS;
            let counts: Vec<u8> = (first..first + COUNTS)
                .flat_map(|c| u16::from(used.contains(&c)).to_be_bytes())
                .collect();
            write_all(&self.file, &counts, place * CLUSTER)?;
            table[i * 8..i * 8 + 8].copy_from_slice(&(place * CLUSTER).to_be_bytes());
        }
        write_all(&self.file, &table, places[0] * CLUSTER)?;
        self.file
            .set_len((used.iter().max().unwrap() + 1) * CLUSTER)?;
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

impl State {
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

    fn write_at(&self, src: &[u8], off: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::ErrorKind::ReadOnlyFilesystem.into());
        }
        self.parts(off, src.len(), |cluster, at, part| {
            {
                // Held during the write, so that the place is not given to other data meanwhile.
                let state = self.state.read().unwrap();
                if let Some(place) = state.place(cluster) {
                    return write_all(&self.file, &src[part], place + at);
                }
            }
            self.write_new(cluster, at, &src[part])
        })
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        let _one = self.flushing.lock().unwrap();
        let freed = std::mem::take(&mut self.state.write().unwrap().freed);
        self.file.sync_data()?;
        self.state.write().unwrap().free.extend(freed);
        Ok(())
    }

    fn write_zeroes(&self, off: u64, len: u64) -> io::Result<()> {
        self.drop_range(off, len, |at, count| {
            self.write_at(&vec![0; count as usize], at)
        })
    }

    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        self.drop_range(off, len, |_, _| Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// The file as another program would check it: by its counts, not by our state.
    fn check(path: &Path) {
        let b = std::fs::read(path).unwrap();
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
        for i in 0..entries {
            let table = be64(&b, l1 + i * 8);
            if table != 0 {
                assert_ne!(table & COPIED, 0);
                count(table & OFFSET);
                for j in 0..ENTRIES as usize {
                    let entry = be64(&b, (table & OFFSET) as usize + j * 8);
                    if entry != 0 {
                        assert_ne!(entry & COPIED, 0);
                        count(entry & OFFSET);
                    }
                }
            }
        }
        for (i, uses) in uses.iter().enumerate() {
            let block = blocks[i / COUNTS as usize] as usize;
            let at = block + i % COUNTS as usize * 2;
            assert_eq!(u16::from_be_bytes([b[at], b[at + 1]]), *uses, "cluster {i}");
            assert!(*uses <= 1);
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
                check(&path);
            }
            drop(disk);
            disk = Qcow2::open(&path, true).unwrap();
            disk.read_at(&mut all, 0).unwrap();
            assert!(all == plain, "round {round}, opened again");
        }
        disk.write_zeroes(0, size).unwrap();
        disk.close().unwrap();
        check(&path);
        drop(disk);
        // Emptied, it gets small again.
        Qcow2::open(&path, true).unwrap().close().unwrap();
        check(&path);
        assert!(std::fs::metadata(&path).unwrap().len() < MIB);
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
        check(&path);
    }

    #[test]
    fn refuses_what_it_does_not_have_and_what_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.qcow2");
        let disk = Qcow2::create(&path, 4 * MIB).unwrap();
        disk.write_at(&[7; 200_000], 0).unwrap();
        assert!(Qcow2::open(&path, true).is_err_and(|e| e.to_string().contains("in use")));
        disk.close().unwrap();
        drop(disk);
        let good = std::fs::read(&path).unwrap();
        let table = (be64(&good, CLUSTER as usize) & OFFSET) as usize;
        let first = good[table..table + 8].to_vec();
        let mut far = first.clone();
        far[1] = 0x7f;
        let cases: [(usize, &[u8]); 9] = [
            (0, b"QFX"),
            (7, &[2]),           // version
            (15, &[1]),          // another file it is based on
            (24, &[0xff; 8]),    // size
            (43, &[0xff; 4]),    // first table
            (63, &[1]),          // snapshots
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
        for _ in 0..3000 {
            let mut bad = good.clone();
            for _ in 0..1 + random(&mut seed) % 4 {
                let areas = [
                    0..HEADER,
                    CLUSTER as usize..CLUSTER as usize + 64,
                    table..table + 64,
                ];
                let area = areas[random(&mut seed) as usize % 3].clone();
                let at = area.start + random(&mut seed) as usize % area.len();
                bad[at] = random(&mut seed) as u8;
            }
            std::fs::write(&path, bad).unwrap();
            if let Ok(disk) = Qcow2::open(&path, false) {
                let mut some = vec![0; 4096];
                let _ = disk.read_at(&mut some, 0);
            }
        }
    }
}

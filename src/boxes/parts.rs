//! The parts of a box's disk, in a GUID partition table: other programs find them too.

use flate2::Crc;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use unkernel_rs::embedded::Image;
use wasmtime::{Result, bail};

const SECTOR: u64 = 512;
const ENTRY: usize = 128;
const ENTRIES: usize = 128;
/// Before the first part and after the last one.
pub const MARGIN: u64 = 1 << 20;
/// "Linux filesystem data", as it is written there.
const KIND: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

fn crc(bytes: &[u8]) -> [u8; 4] {
    let mut crc = Crc::new();
    crc.update(bytes);
    crc.sum().to_le_bytes()
}

/// Writes the table: names and places of the parts, which start at whole MiB. `id` is the box's.
pub fn write(disk: &dyn Image, id: [u8; 16], parts: &[(&str, Range<u64>)]) -> io::Result<()> {
    let last = disk.size() / SECTOR - 1;
    let table_sectors = (ENTRY * ENTRIES) as u64 / SECTOR;
    let mut table = vec![0; ENTRY * ENTRIES];
    for (i, (name, range)) in parts.iter().enumerate() {
        let entry = &mut table[i * ENTRY..][..ENTRY];
        entry[..16].copy_from_slice(&KIND);
        entry[16..32].copy_from_slice(&id);
        entry[16] ^= i as u8 + 1;
        entry[32..40].copy_from_slice(&(range.start / SECTOR).to_le_bytes());
        entry[40..48].copy_from_slice(&(range.end / SECTOR - 1).to_le_bytes());
        for (at, c) in entry[56..].chunks_mut(2).zip(name.encode_utf16()) {
            at.copy_from_slice(&c.to_le_bytes());
        }
    }
    let header = |this: u64, other: u64, table_at: u64| {
        let mut h = vec![0; SECTOR as usize];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..16].copy_from_slice(&[0, 0, 1, 0, 92, 0, 0, 0]);
        for (at, value) in [
            (24, this),
            (32, other),
            (40, MARGIN / SECTOR),
            (48, last - MARGIN / SECTOR),
            (72, table_at),
        ] {
            h[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        h[56..72].copy_from_slice(&id);
        h[80] = ENTRIES as u8;
        h[84] = ENTRY as u8;
        h[88..92].copy_from_slice(&crc(&table));
        let sum = crc(&h[..92]);
        h[16..20].copy_from_slice(&sum);
        h
    };
    // For programs that do not know such tables: all of it is taken.
    let mut mbr = vec![0; SECTOR as usize];
    mbr[446..458].copy_from_slice(&[0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff, 1, 0, 0, 0]);
    mbr[458..462].copy_from_slice(&(last.min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.write_at(&mbr, 0)?;
    disk.write_at(&header(1, last, 2), SECTOR)?;
    disk.write_at(&table, 2 * SECTOR)?;
    let copy = last - table_sectors;
    disk.write_at(&table, copy * SECTOR)?;
    disk.write_at(&header(last, 1, copy), last * SECTOR)
}

/// The parts named so, and the id of the box.
pub fn read<const N: usize>(
    disk: &dyn Image,
    names: [&str; N],
) -> Result<([u8; 16], [Range<u64>; N])> {
    let mut start = vec![0; 2 * SECTOR as usize + ENTRY * ENTRIES];
    if disk.size() < start.len() as u64 {
        bail!("it is not a box of pocketbox");
    }
    disk.read_at(&mut start, 0)?;
    let (header, table) = start[SECTOR as usize..].split_at(SECTOR as usize);
    if !header.starts_with(b"EFI PART") || header[88..92] != crc(table) {
        bail!("it is not a box of pocketbox");
    }
    let number = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap());
    let mut found = [const { 0..0 }; N];
    for (name, found) in names.iter().zip(&mut found) {
        let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let Some(entry) = table
            .chunks(ENTRY)
            .find(|e| e[56..].starts_with(&wide) && e[56 + wide.len()..][..2] == [0, 0])
        else {
            bail!("it is not a box of pocketbox");
        };
        let (first, last) = (number(&entry[32..40]), number(&entry[40..48]));
        if first > last || last >= disk.size() / SECTOR {
            bail!("it is damaged: part {name}");
        }
        *found = first * SECTOR..(last + 1) * SECTOR;
    }
    Ok((header[56..72].try_into().unwrap(), found))
}

/// A part of a disk as a disk.
pub struct Part {
    pub disk: Arc<dyn Image>,
    pub range: Range<u64>,
    pub writable: bool,
}

impl Part {
    fn at(&self, off: u64, len: u64) -> io::Result<u64> {
        match off.checked_add(len) {
            Some(end) if end <= self.size() => Ok(self.range.start + off),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    fn at_to_write(&self, off: u64, len: u64) -> io::Result<u64> {
        if !self.writable {
            return Err(io::ErrorKind::ReadOnlyFilesystem.into());
        }
        self.at(off, len)
    }
}

impl Image for Part {
    fn size(&self) -> u64 {
        self.range.end - self.range.start
    }
    fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        self.disk.read_at(dst, self.at(off, dst.len() as u64)?)
    }
    fn writable(&self) -> bool {
        self.writable
    }
    fn write_at(&self, src: &[u8], off: u64) -> io::Result<()> {
        self.disk
            .write_at(src, self.at_to_write(off, src.len() as u64)?)
    }
    fn write_zeroes(&self, off: u64, len: u64) -> io::Result<()> {
        self.disk.write_zeroes(self.at_to_write(off, len)?, len)
    }
    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        self.disk.discard(self.at_to_write(off, len)?, len)
    }
    fn flush(&self) -> io::Result<()> {
        self.disk.flush()
    }
}

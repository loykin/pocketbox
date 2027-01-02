//! A box that was paused in the middle of its work. Its memory is after the end of its disk, where
//! qcow2 files have the memory of machines, so snapshots and copies of the box have it too.
//!
//! It goes with the disk as it was at that moment, so it is gone before the guest writes there.

use super::qcow2::Qcow2;
use crate::error::outside;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc, read::DeflateDecoder};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use unkernel_rs::embedded::Image;
use unkernel_rs::{DEFAULT_BUNDLE_SHA256, RamSnapshot, VmConfig};
use wasmtime::{Result, bail, format_err};

const MAGIC: &[u8; 16] = b"pocketbox paused";
/// To be raised when a memory from before cannot go on for another reason than its kernel, such as
/// what we change in that.
const VERSION: u32 = 3;
const HEAD: usize = 1 << 16;
const BLOCK: usize = 1 << 20;

/// Memory of version 3 from before its kernel was kept with it has this one.
fn first_kernel() -> String {
    "9e8171f9f2754424805ae17fe13daed2afe81dc73897c3671557c44002a974c8".into()
}

/// What there is to know about a paused box before it goes on.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub struct PauseInfo {
    pub(super) version: u32,
    /// The digest of its kernel.
    #[serde(default = "first_kernel")]
    pub(super) kernel: String,
    /// Whether our engine ran it: the other one keeps what programs do elsewhere.
    pub(super) engine: bool,
    /// In seconds since 1970.
    pub(super) since: u64,
    /// What it was started for; nothing is a shell.
    pub command: Vec<String>,
    /// Whether that has a terminal, which it needs to go on.
    pub terminal: bool,
    /// Whether a [`Machine`](crate::Machine) had it. Then `command` says nothing: what ran in it
    /// goes on in another one.
    #[serde(default)]
    pub machine: bool,
    /// Whether it had a folder at /work.
    pub work: bool,
    /// As in the [`Settings`](super::Settings), that it ran with.
    pub mem: Option<u32>,
    /// As in the [`Settings`](super::Settings), that it ran with.
    pub cpus: Option<u32>,
    /// As in the [`Settings`](super::Settings), that it ran with.
    pub allow_hosts: Vec<String>,
    /// As in the [`Settings`](super::Settings), that it ran with.
    pub publish: Vec<String>,
}

impl PauseInfo {
    pub(super) fn version() -> u32 {
        VERSION
    }

    pub(super) fn kernel() -> String {
        DEFAULT_BUNDLE_SHA256.into()
    }

    /// For one that a machine with these settings had.
    pub(crate) fn of_machine(settings: &super::Settings, work: bool) -> Self {
        Self {
            version: VERSION,
            kernel: Self::kernel(),
            engine: pocketbox_cpu::enabled(),
            since: 0,
            command: Vec::new(),
            terminal: false,
            machine: true,
            work,
            mem: settings.mem,
            cpus: settings.cpus,
            allow_hosts: settings.allow_hosts.clone(),
            publish: settings.publish.clone(),
        }
    }

    /// When it was paused.
    pub fn since(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(self.since)
    }

    /// An error that says why it cannot go on here, if it cannot.
    pub fn check(&self) -> crate::Result<()> {
        outside(|| self.can_go_on())
    }

    fn can_go_on(&self) -> Result<()> {
        if self.version != VERSION || self.kernel != DEFAULT_BUNDLE_SHA256 {
            bail!("it was paused by a pocketbox with another kernel, which it needs to go on");
        }
        if self.engine != pocketbox_cpu::enabled() {
            bail!("it was paused on a processor that ran it in another way");
        }
        Ok(())
    }
}

/// The memory in the file of a box.
pub struct Memory {
    disk: Arc<Qcow2>,
    /// Whether it may be there.
    there: AtomicBool,
    one: Mutex<()>,
}

impl Memory {
    pub fn new(disk: Arc<Qcow2>) -> Self {
        Self {
            disk,
            there: AtomicBool::new(true),
            one: Mutex::new(()),
        }
    }

    pub fn info(&self) -> Result<Option<PauseInfo>> {
        let mut head = vec![0; HEAD];
        self.disk.read_after(&mut head, 0)?;
        let Some(rest) = head.strip_prefix(MAGIC) else {
            return Ok(None);
        };
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        let info = serde_json::from_slice(&rest[..end]);
        info.map(Some)
            .map_err(|e| format_err!("its memory is damaged: {e}"))
    }

    pub fn write(&self, info: &PauseInfo, rest: &[u8], snapshot: &RamSnapshot) -> Result<()> {
        let mut head = MAGIC.to_vec();
        head.extend(serde_json::to_vec(info)?);
        if head.len() >= HEAD {
            bail!("its command is too long to be kept");
        }
        head.resize(HEAD, 0);
        let written = (|| -> Result<()> {
            self.disk.reserve_after()?;
            let mut out = Blocks::new(&self.disk);
            out.write_all(&(rest.len() as u32).to_le_bytes())?;
            out.write_all(rest)?;
            snapshot.write_to(&mut out)?;
            out.finish()?;
            // Only what is complete counts.
            self.disk.flush()?;
            self.disk.write_after(&head, 0)?;
            self.disk.flush()?;
            Ok(())
        })();
        if written.is_err() {
            let _ = self.disk.drop_after(0);
        }
        written
    }

    /// What `write` got.
    pub fn read(&self, cfg: &VmConfig) -> Result<(Vec<u8>, RamSnapshot)> {
        let mut from = Blocks::new(&self.disk);
        let mut count = [0; 4];
        from.read_exact(&mut count)?;
        let mut rest = Vec::new();
        let count = u32::from_le_bytes(count).into();
        (&mut from).take(count).read_to_end(&mut rest)?;
        let snapshot = RamSnapshot::read_from(&mut from, cfg)?;
        Ok((rest, snapshot))
    }

    /// The disk is about to change, or the memory not wanted: the box starts anew from now on.
    pub fn forget(&self) -> io::Result<()> {
        if !self.there.load(Ordering::Acquire) {
            return Ok(());
        }
        let _one = self.one.lock().unwrap();
        if self.there.load(Ordering::Acquire) {
            if self.disk.has_after() {
                self.disk.drop_after(HEAD as u64)?;
                self.disk.flush()?;
            }
            self.there.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Gives its place in the file back.
    pub fn free(&self) -> io::Result<()> {
        self.forget()?;
        if self.disk.has_after() {
            self.disk.drop_after(0)?;
        }
        Ok(())
    }
}

/// The disk of the guest: with the first change to it, the memory does not fit any more.
pub struct Data {
    pub part: Arc<dyn Image>,
    pub memory: Arc<Memory>,
}

impl Image for Data {
    fn size(&self) -> u64 {
        self.part.size()
    }
    fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        self.part.read_at(dst, off)
    }
    fn writable(&self) -> bool {
        self.part.writable()
    }
    fn write_at(&self, src: &[u8], off: u64) -> io::Result<()> {
        self.memory.forget()?;
        self.part.write_at(src, off)
    }
    fn write_zeroes(&self, off: u64, len: u64) -> io::Result<()> {
        self.memory.forget()?;
        self.part.write_zeroes(off, len)
    }
    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        self.memory.forget()?;
        self.part.discard(off, len)
    }
    fn flush(&self) -> io::Result<()> {
        self.part.flush()
    }
}

/// A stream after the head, in blocks that are compressed at the same time. Each has the size of
/// what is in it, that of the compressed form and a checksum before it.
struct Blocks<'a> {
    disk: &'a Qcow2,
    at: u64,
    plain: Vec<u8>,
    read: usize,
    batch: usize,
}

const NOTE: usize = 12;

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(bytes);
    crc.sum()
}

/// `each` of the list, at the same time.
fn all<T: Sync, U: Send>(
    list: &[T],
    each: impl Fn(&T) -> io::Result<U> + Sync,
) -> io::Result<Vec<U>> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = list.iter().map(|one| scope.spawn(|| each(one))).collect();
        let results = threads.into_iter();
        results
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| Err(io::ErrorKind::Other.into()))
            })
            .collect()
    })
}

impl<'a> Blocks<'a> {
    fn new(disk: &'a Qcow2) -> Self {
        let batch = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
        Self {
            disk,
            at: HEAD as u64,
            plain: Vec::new(),
            read: 0,
            batch,
        }
    }

    fn put(&mut self) -> io::Result<()> {
        let blocks: Vec<&[u8]> = self.plain.chunks(BLOCK).collect();
        let small = all(&blocks, |block| {
            let mut out = Vec::with_capacity(BLOCK / 2);
            for number in [block.len() as u32, 0, crc(block)] {
                out.extend(number.to_le_bytes());
            }
            let mut out = DeflateEncoder::new(out, Compression::fast());
            out.write_all(block)?;
            let mut out = out.finish()?;
            let count = (out.len() - NOTE) as u32;
            out[4..8].copy_from_slice(&count.to_le_bytes());
            Ok(out)
        })?;
        let small = small.concat();
        self.disk.write_after(&small, self.at)?;
        self.at += small.len() as u64;
        self.plain.clear();
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        self.put()?;
        self.disk.write_after(&[0; NOTE], self.at)
    }

    fn get(&mut self) -> io::Result<()> {
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, "its memory is damaged");
        let mut blocks = Vec::new();
        while blocks.len() < self.batch {
            let mut note = [0; NOTE];
            self.disk.read_after(&mut note, self.at)?;
            let number = |i: usize| u32::from_le_bytes(note[i..i + 4].try_into().unwrap());
            let (size, count, sum) = (number(0) as usize, number(4) as usize, number(8));
            if size == 0 {
                break;
            }
            if size > BLOCK || count > 2 * BLOCK {
                return Err(damaged());
            }
            let mut small = vec![0; count];
            self.disk.read_after(&mut small, self.at + NOTE as u64)?;
            self.at += (NOTE + count) as u64;
            blocks.push((size, sum, small));
        }
        let blocks = all(&blocks, |(size, sum, small)| {
            let mut out = Vec::with_capacity(*size);
            let mut from = DeflateDecoder::new(&small[..]).take(*size as u64 + 1);
            from.read_to_end(&mut out)?;
            if out.len() != *size || crc(&out) != *sum {
                return Err(damaged());
            }
            Ok(out)
        })?;
        self.plain = blocks.concat();
        self.read = 0;
        Ok(())
    }
}

impl Write for Blocks<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(self.batch * BLOCK - self.plain.len());
        self.plain.extend(&bytes[..count]);
        if self.plain.len() == self.batch * BLOCK {
            self.put()?;
        }
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Blocks<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.read == self.plain.len() {
            self.get()?;
        }
        let there = &self.plain[self.read..];
        let count = there.len().min(dst.len());
        dst[..count].copy_from_slice(&there[..count]);
        self.read += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::PauseInfo;

    #[test]
    fn a_memory_goes_on_with_its_own_kernel_only() {
        let mut info = PauseInfo::of_machine(&super::super::Settings::default(), false);
        info.check().unwrap();
        // From before its kernel was kept with it.
        let mut old = serde_json::to_value(&info).unwrap();
        old.as_object_mut().unwrap().remove("kernel").unwrap();
        let old: PauseInfo = serde_json::from_value(old).unwrap();
        assert_eq!(old.kernel, super::first_kernel());
        info.kernel = "another".into();
        let error = info.check().unwrap_err().to_string();
        assert!(error.contains("another kernel"), "{error}");
    }
}

//! A compressed disk image that can be read at any offset: chunks of one size, each compressed
//! on its own, then where each one ends.

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use unkernel_rs::disk::Image;

pub const CHUNK: usize = 128 << 10;
/// Decompressed chunks kept: the guest caches what it read itself.
const KEPT: usize = 64;

/// Compresses what is written to it.
pub struct Writer<W> {
    out: W,
    full: Vec<Vec<u8>>,
    now: Vec<u8>,
    size: u64,
    ends: Vec<u64>,
    threads: usize,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            full: Vec::new(),
            now: Vec::with_capacity(CHUNK),
            size: 0,
            ends: Vec::new(),
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }

    fn compress(&mut self) -> io::Result<()> {
        let full = std::mem::take(&mut self.full);
        let each = full.len().div_ceil(self.threads).max(1);
        let done = std::thread::scope(|s| {
            let work: Vec<_> = full
                .chunks(each)
                .map(|part| s.spawn(move || part.iter().map(|c| deflate(c)).collect::<Vec<_>>()))
                .collect();
            work.into_iter()
                .flat_map(|w| w.join().expect("compressing does not panic"))
                .collect::<Vec<_>>()
        });
        for chunk in done {
            let chunk = chunk?;
            self.out.write_all(&chunk)?;
            self.ends
                .push(self.ends.last().unwrap_or(&0) + chunk.len() as u64);
        }
        Ok(())
    }

    /// The image's size, and the end of each chunk from the start of the first.
    pub fn finish(mut self) -> io::Result<(u64, Vec<u64>)> {
        if !self.now.is_empty() {
            self.full.push(std::mem::take(&mut self.now));
        }
        self.compress()?;
        Ok((self.size, self.ends))
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(CHUNK - self.now.len());
        self.now.extend_from_slice(&buf[..n]);
        self.size += n as u64;
        if self.now.len() == CHUNK {
            let full = std::mem::replace(&mut self.now, Vec::with_capacity(CHUNK));
            self.full.push(full);
            if self.full.len() == self.threads * 16 {
                self.compress()?;
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A chunk that does not get smaller stays as it is, which its length tells.
fn deflate(chunk: &[u8]) -> io::Result<Vec<u8>> {
    let mut to = DeflateEncoder::new(Vec::with_capacity(CHUNK), Compression::best());
    to.write_all(chunk)?;
    let small = to.finish()?;
    Ok(if small.len() < chunk.len() {
        small
    } else {
        chunk.to_vec()
    })
}

type Chunk = Arc<Vec<u8>>;

/// The image, read from a part of `file`.
pub struct Chunks {
    file: File,
    start: u64,
    size: u64,
    ends: Vec<u64>,
    kept: Mutex<VecDeque<(usize, Chunk)>>,
}

impl Chunks {
    pub fn new(file: File, start: u64, size: u64, ends: Vec<u64>) -> io::Result<Self> {
        if ends.len() as u64 != size.div_ceil(CHUNK as u64) || !ends.is_sorted() {
            return Err(io::Error::other("the packed image is damaged"));
        }
        Ok(Self {
            file,
            start,
            size,
            ends,
            kept: Mutex::new(VecDeque::new()),
        })
    }

    fn chunk(&self, i: usize) -> io::Result<Chunk> {
        if let Some((_, chunk)) = self.kept.lock().unwrap().iter().find(|(n, _)| *n == i) {
            return Ok(chunk.clone());
        }
        let from = if i == 0 { 0 } else { self.ends[i - 1] };
        let want = (self.size - (i * CHUNK) as u64).min(CHUNK as u64) as usize;
        let len = (self.ends[i] - from) as usize;
        if len > want {
            return Err(io::Error::other("the packed image is damaged"));
        }
        let mut raw = vec![0; len];
        read_at(&self.file, &mut raw, self.start + from)?;
        let chunk = if len == want {
            raw
        } else {
            let mut chunk = Vec::with_capacity(want);
            DeflateDecoder::new(&raw[..])
                .take(want as u64 + 1)
                .read_to_end(&mut chunk)?;
            if chunk.len() != want {
                return Err(io::Error::other("the packed image is damaged"));
            }
            chunk
        };
        let chunk = Arc::new(chunk);
        let mut kept = self.kept.lock().unwrap();
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back((i, chunk.clone()));
        Ok(chunk)
    }
}

impl Image for Chunks {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, mut dst: &mut [u8], mut off: u64) -> io::Result<()> {
        if off
            .checked_add(dst.len() as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        while !dst.is_empty() {
            let chunk = self.chunk((off / CHUNK as u64) as usize)?;
            let from = &chunk[(off % CHUNK as u64) as usize..];
            let n = from.len().min(dst.len());
            let (now, rest) = dst.split_at_mut(n);
            now.copy_from_slice(&from[..n]);
            dst = rest;
            off += n as u64;
        }
        Ok(())
    }
}

#[cfg(unix)]
pub fn read_at(file: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, off)
}

#[cfg(windows)]
pub fn read_at(file: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

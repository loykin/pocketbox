//! A disk whose changes are only for now: they go to a temporary file, and what is under it stays.

use pocketbox_host::files::{read_or_zeros, write_all_at};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::sync::{Arc, RwLock};
use unkernel_rs::embedded::Image;

const BLOCK: u64 = 4096;
/// The place of a block that has only zeros.
const ZEROS: u64 = u64::MAX;

pub struct Overlay {
    base: Arc<dyn Image>,
    file: File,
    changed: RwLock<Changed>,
}

#[derive(Default)]
struct Changed {
    /// Where in the file the blocks are that are not as below.
    places: HashMap<u64, u64>,
    end: u64,
}

/// The parts of these bytes that are in one block each: the block, where in it and how many.
fn blocks(off: u64, len: u64) -> impl Iterator<Item = (u64, u64, usize)> {
    let end = off + len;
    (off / BLOCK..end.div_ceil(BLOCK)).map(move |block| {
        let start = off.max(block * BLOCK);
        let count = end.min((block + 1) * BLOCK) - start;
        (block, start % BLOCK, count as usize)
    })
}

impl Overlay {
    pub fn new(base: Arc<dyn Image>) -> io::Result<Self> {
        Ok(Self {
            base,
            file: tempfile::tempfile()?,
            changed: RwLock::default(),
        })
    }

    fn read(&self, changed: &Changed, mut dst: &mut [u8], off: u64) -> io::Result<()> {
        // Neighbours in the same file are read at once.
        let mut parts = blocks(off, dst.len() as u64).peekable();
        while let Some((block, at, mut count)) = parts.next() {
            let place = changed.places.get(&block).copied();
            let mut last = (block, place);
            while let Some((next, _, more)) = parts.next_if(|(next, ..)| {
                let theirs = changed.places.get(next).copied();
                match (last.1, theirs) {
                    (None, None) | (Some(ZEROS), Some(ZEROS)) => true,
                    (Some(a), Some(b)) => a != ZEROS && b != ZEROS && b == a + BLOCK,
                    _ => false,
                }
            }) {
                last = (next, changed.places.get(&next).copied());
                count += more;
            }
            let (now, rest) = dst.split_at_mut(count);
            match place {
                None => self.base.read_at(now, block * BLOCK + at)?,
                Some(ZEROS) => now.fill(0),
                Some(place) => read_or_zeros(&self.file, now, place + at)?,
            }
            dst = rest;
        }
        Ok(())
    }
}

impl Image for Overlay {
    fn size(&self) -> u64 {
        self.base.size()
    }

    fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
        self.read(&self.changed.read().unwrap(), dst, off)
    }

    fn writable(&self) -> bool {
        true
    }

    fn write_at(&self, src: &[u8], off: u64) -> io::Result<()> {
        if src.is_empty() {
            return Ok(());
        }
        let changed = &mut *self.changed.write().unwrap();
        // Whole blocks, with what is there already around it.
        let start = off / BLOCK * BLOCK;
        let end = (off + src.len() as u64).next_multiple_of(BLOCK);
        let mut whole = vec![0; (end - start) as usize];
        if off != start {
            self.read(changed, &mut whole[..BLOCK as usize], start)?;
        }
        if off + src.len() as u64 != end {
            let last = whole.len() - BLOCK as usize;
            self.read(changed, &mut whole[last..], end - BLOCK)?;
        }
        let at = (off - start) as usize;
        whole[at..at + src.len()].copy_from_slice(src);

        let first = start / BLOCK;
        let count = whole.len() as u64 / BLOCK;
        let place = |changed: &Changed, i: u64| {
            let place = changed.places.get(&(first + i)).copied();
            place.filter(|place| *place != ZEROS)
        };
        let mut i = 0;
        while i < count {
            // Those that have a place are written there, neighbours without one together.
            let old = place(changed, i);
            let to = old.unwrap_or(changed.end);
            let mut next = i + 1;
            while next < count
                && match old {
                    Some(_) => place(changed, next) == Some(to + (next - i) * BLOCK),
                    None => place(changed, next).is_none(),
                }
            {
                next += 1;
            }
            let bytes = &whole[(i * BLOCK) as usize..(next * BLOCK) as usize];
            write_all_at(&self.file, bytes, to)?;
            if old.is_none() {
                changed.end += bytes.len() as u64;
                let new = (i..next).map(|n| (first + n, to + (n - i) * BLOCK));
                changed.places.extend(new);
            }
            i = next;
        }
        Ok(())
    }

    fn write_zeroes(&self, off: u64, len: u64) -> io::Result<()> {
        for (block, at, count) in blocks(off, len) {
            if count as u64 == BLOCK {
                let places = &mut self.changed.write().unwrap().places;
                places.insert(block, ZEROS);
            } else {
                self.write_at(&vec![0; count], block * BLOCK + at)?;
            }
        }
        Ok(())
    }

    fn discard(&self, _off: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Vec<u8>);

    impl Image for Fixed {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, dst: &mut [u8], off: u64) -> io::Result<()> {
            dst.copy_from_slice(&self.0[off as usize..][..dst.len()]);
            Ok(())
        }
    }

    #[test]
    fn changes_are_what_is_read_and_the_base_stays() {
        let size = 64 * BLOCK as usize;
        let mut known: Vec<u8> = (0..size).map(|i| (i / 7) as u8).collect();
        let base = Arc::new(Fixed(known.clone()));
        let disk = Overlay::new(base.clone()).unwrap();
        let mut seed = 1u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        for i in 0..3000 {
            let off = random(size);
            let mut len = random((size - off).min(5 * BLOCK as usize)) + 1;
            let mut at = off;
            if i % 3 == 0 {
                // As file systems do.
                at -= at % BLOCK as usize;
                len = len.next_multiple_of(BLOCK as usize).min(size - at);
            }
            match random(3) {
                0 => {
                    known[at..at + len].fill(0);
                    disk.write_zeroes(at as u64, len as u64).unwrap();
                }
                1 => {
                    let new: Vec<u8> = (0..len).map(|n| (n + i) as u8).collect();
                    known[at..at + len].copy_from_slice(&new);
                    disk.write_at(&new, at as u64).unwrap();
                }
                _ => {
                    let mut read = vec![1; len];
                    disk.read_at(&mut read, at as u64).unwrap();
                    assert!(read == known[at..at + len], "{i}");
                }
            }
        }
        let mut read = vec![1; size];
        disk.read_at(&mut read, 0).unwrap();
        assert!(read == known);
        assert!((0..size).all(|i| base.0[i] == (i / 7) as u8));
    }
}

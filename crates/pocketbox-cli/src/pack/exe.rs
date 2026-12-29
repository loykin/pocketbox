//! Puts a pack behind an executable and finds it there.
//!
//! A slot in the executable says where the pack is, so that it does not matter what a signature
//! adds at the end. On macOS the pack becomes part of the last segment, as only then the file
//! can be signed, and it has to be signed to run.

use super::chunks::read_at;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use wasmtime::{Result, bail};

#[repr(C)]
struct Slot {
    magic: [u8; 16],
    /// Where the [`Pack`] is, and its length; 0 in what the compiler makes.
    at: [u8; 8],
    len: [u8; 8],
}

#[used]
static SLOT: Slot = Slot {
    magic: *b"\x7fpocketbox pack\x01",
    at: [0; 8],
    len: [0; 8],
};

fn slot() -> Slot {
    // SAFETY: a static. Volatile, as the file was changed after it was compiled.
    unsafe { std::ptr::read_volatile(&raw const SLOT) }
}

/// What is at the end of a pack, behind the image.
#[derive(Serialize, Deserialize)]
pub struct Pack {
    /// Tells its Linux from others.
    pub id: String,
    /// Arguments that go before those of the user.
    pub args: Vec<String>,
    /// The length of the executable without the pack.
    pub base: u64,
    /// Where the image starts, its size when read, and the ends of its chunks.
    pub start: u64,
    pub size: u64,
    pub ends: Vec<u64>,
    /// What commands in its Linux get if they are given nothing else.
    #[serde(default)]
    pub given: Given,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Given {
    pub env: BTreeMap<String, String>,
    pub user: Option<String>,
    pub workdir: Option<String>,
}

fn load(file: &File, at: [u8; 8], len: [u8; 8]) -> Result<Option<Pack>> {
    let (at, len) = (u64::from_le_bytes(at), u64::from_le_bytes(len));
    if len == 0 {
        return Ok(None);
    }
    if at.checked_add(len).is_none_or(|end| {
        file.metadata()
            .map_or(true, |m| end > m.len() || len > 64 << 20)
    }) {
        bail!("the executable is not complete");
    }
    let mut json = vec![0; len as usize];
    read_at(file, &mut json, at)?;
    Ok(Some(serde_json::from_slice(&json)?))
}

/// The pack of the running program.
pub fn own() -> Result<Option<(File, Pack)>> {
    let slot = slot();
    if u64::from_le_bytes(slot.len) == 0 {
        return Ok(None);
    }
    let file = File::open(std::env::current_exe()?)?;
    Ok(load(&file, slot.at, slot.len)?.map(|pack| (file, pack)))
}

fn find_slot(bytes: &[u8], path: &Path) -> Result<usize> {
    let magic = slot().magic;
    let mut found = bytes
        .windows(magic.len())
        .enumerate()
        .filter(|(_, w)| *w == magic)
        .map(|(i, _)| i);
    let Some(slot) = found.next() else {
        bail!("{} is not a pocketbox of this version", path.display());
    };
    if found.next().is_some() || slot + size_of::<Slot>() > bytes.len() {
        bail!("{}: cannot tell where its pack is", path.display());
    }
    Ok(slot)
}

fn pack_at(bytes: &[u8], slot: usize, file: &File) -> Result<Option<Pack>> {
    let field = |at: usize| bytes[at..at + 8].try_into().unwrap();
    load(file, field(slot + 16), field(slot + 24))
}

/// The pack of the executable at `path`.
pub fn of(path: &Path) -> Result<Option<(File, Pack)>> {
    let bytes =
        std::fs::read(path).map_err(|e| wasmtime::format_err!("{}: {e}", path.display()))?;
    let file = File::open(path)?;
    Ok(pack_at(&bytes, find_slot(&bytes, path)?, &file)?.map(|pack| (file, pack)))
}

/// An executable to put a pack behind.
pub struct Base {
    bytes: Vec<u8>,
    slot: usize,
}

const MACHO: u32 = 0xfeed_facf;
const LC_SYMTAB: u32 = 2;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;

impl Base {
    /// `path` without the pack and the signature it may have.
    pub fn read(path: &Path) -> Result<Self> {
        let mut bytes = std::fs::read(path)?;
        let slot = find_slot(&bytes, path)?;
        if let Some(pack) = pack_at(&bytes, slot, &File::open(path)?)? {
            bytes.truncate(pack.base as usize);
        }
        let mut base = Self { bytes, slot };
        if base.is_macho() {
            base.remove_signature()?;
        }
        Ok(base)
    }

    pub fn is_macho(&self) -> bool {
        self.u32(0) == Some(MACHO)
    }

    pub fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let bytes = self.bytes.get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn u64(&self, at: usize) -> Option<u64> {
        let bytes = self.bytes.get(at..at + 8)?;
        Some(u64::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn set(&mut self, at: usize, bytes: &[u8]) {
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// Offset, kind and length of each load command.
    fn commands(&self) -> Result<Vec<(usize, u32, usize)>> {
        let mut out = Vec::new();
        let mut at = 32;
        for _ in 0..self.u32(16).unwrap_or(0) {
            let (Some(kind), Some(len)) = (self.u32(at), self.u32(at + 4)) else {
                bail!("the executable's load commands are damaged");
            };
            if len < 8 || at + len as usize > self.bytes.len() {
                bail!("the executable's load commands are damaged");
            }
            out.push((at, kind, len as usize));
            at += len as usize;
        }
        Ok(out)
    }

    fn remove_signature(&mut self) -> Result<()> {
        let commands = self.commands()?;
        let Some(&(at, kind, len)) = commands.last() else {
            return Ok(());
        };
        if kind != LC_CODE_SIGNATURE {
            if commands.iter().any(|c| c.1 == LC_CODE_SIGNATURE) {
                bail!("the executable's signature is not where it can be removed");
            }
            return Ok(());
        }
        let data = self.u32(at + 8).unwrap() as usize;
        // Behind a pack that was removed, it is gone already.
        self.bytes.truncate(data);
        self.bytes[at..at + len].fill(0);
        let (count, size) = (self.u32(16).unwrap(), self.u32(20).unwrap());
        self.set(16, &(count - 1).to_le_bytes());
        self.set(20, &(size - len as u32).to_le_bytes());
        Ok(())
    }

    /// Writes it to `out`, which has the image from [`Base::len`] to its end, with `pack`.
    pub fn finish(mut self, out: &mut File, pack: &Pack) -> Result<()> {
        let json = serde_json::to_vec(pack)?;
        let at = out.seek(SeekFrom::End(0))?;
        out.write_all(&json)?;
        // The signature starts at a multiple of 16.
        let end = (at + json.len() as u64).next_multiple_of(16);
        out.set_len(end)?;
        self.set(self.slot + 16, &at.to_le_bytes());
        self.set(self.slot + 24, &(json.len() as u64).to_le_bytes());
        if self.is_macho() {
            self.extend_last_segment(end)?;
        }
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&self.bytes)?;
        Ok(out.sync_all()?)
    }

    fn extend_last_segment(&mut self, end: u64) -> Result<()> {
        let mut done = 0;
        for (at, kind, _) in self.commands()? {
            if kind == LC_SEGMENT_64 && self.bytes[at + 8..].starts_with(b"__LINKEDIT\0") {
                let len = end - self.u64(at + 40).unwrap();
                self.set(at + 48, &len.to_le_bytes());
                self.set(at + 32, &len.next_multiple_of(16 << 10).to_le_bytes());
                done += 1;
            } else if kind == LC_SYMTAB {
                // Its strings are the last thing in the segment, and have to stay that.
                let len = end - u64::from(self.u32(at + 16).unwrap());
                let Ok(len) = u32::try_from(len) else {
                    bail!("a pack for macOS is limited to 4 GiB");
                };
                self.set(at + 20, &len.to_le_bytes());
                done += 1;
            }
        }
        if done != 2 {
            bail!("the executable's segments are not as expected");
        }
        Ok(())
    }
}

/// Signs a macOS executable: `-` is a signature without an identity.
pub fn sign(path: &Path, identity: &str) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("an executable for macOS can only be made on macOS, which signs it");
    }
    let mut entitlements = tempfile::NamedTempFile::new()?;
    entitlements.write_all(include_bytes!("../../../../scripts/pocketbox.entitlements"))?;
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", identity, "--entitlements"])
        .args([entitlements.path(), path])
        .output()?;
    if !out.status.success() {
        bail!("codesign: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Makes `file` executable, where that is a property of a file.
pub fn make_executable(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

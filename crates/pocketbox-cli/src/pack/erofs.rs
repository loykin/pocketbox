//! Writes a directory tree as an EROFS image, uncompressed: what holds the image compresses it.
//!
//! The layout is the superblock, all inodes (extended form) with the ends of short contents
//! behind them, then the remaining contents, everything else in whole blocks.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

const BLOCK: u64 = 4096;
const SLOT: u64 = 32;
const INODE: u64 = 64;
const DIRENT: usize = 12;
const PLAIN: u16 = 0;
const INLINE: u16 = 2;

pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;
pub const S_IFCHR: u16 = 0o020000;
pub const S_IFBLK: u16 = 0o060000;
pub const S_IFIFO: u16 = 0o010000;

/// Index into [`Tree::nodes`].
pub type Id = usize;

pub struct Node<C> {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub kind: Kind<C>,
}

pub enum Kind<C> {
    Dir(BTreeMap<Vec<u8>, Id>),
    File {
        size: u64,
        content: C,
    },
    Link(Vec<u8>),
    /// Major and minor number; both 0 for a FIFO.
    Device(u32, u32),
}

pub struct Tree<C> {
    pub nodes: Vec<Node<C>>,
}

impl<C> Tree<C> {
    pub const ROOT: Id = 0;

    pub fn new() -> Self {
        Self {
            nodes: vec![Self::dir(0o755)],
        }
    }

    fn dir(mode: u16) -> Node<C> {
        Node {
            mode: S_IFDIR | mode,
            uid: 0,
            gid: 0,
            mtime: 0,
            kind: Kind::Dir(BTreeMap::new()),
        }
    }

    pub fn get(&self, path: &[u8]) -> Option<Id> {
        let mut at = Self::ROOT;
        for name in parts(path) {
            let Kind::Dir(entries) = &self.nodes[at].kind else {
                return None;
            };
            at = *entries.get(name)?;
        }
        Some(at)
    }

    /// What is at `path`, where links lead.
    pub fn resolve(&self, path: &[u8]) -> Option<Id> {
        self.follow(path, 0)
    }

    fn follow(&self, path: &[u8], depth: u32) -> Option<Id> {
        let mut at = Self::ROOT;
        let mut here = Vec::new();
        for name in parts(path) {
            let Kind::Dir(entries) = &self.nodes[at].kind else {
                return None;
            };
            if name == b".." {
                here = normal(&[&here[..], b"/.."].concat());
                at = self.follow(&here, depth)?;
                continue;
            }
            at = *entries.get(name)?;
            let parent = here.clone();
            here.push(b'/');
            here.extend_from_slice(name);
            if let Kind::Link(target) = &self.nodes[at].kind {
                if depth > 16 {
                    return None;
                }
                let from = if target.starts_with(b"/") {
                    &[][..]
                } else {
                    &parent
                };
                here = normal(&[from, b"/", target].concat());
                at = self.follow(&here, depth + 1)?;
            }
        }
        Some(at)
    }

    /// Takes `name` out of the directory `parent`, if both are there.
    pub fn remove(&mut self, parent: &[u8], name: &[u8]) {
        if let Some(at) = self.resolve(parent)
            && let Kind::Dir(entries) = &mut self.nodes[at].kind
        {
            entries.remove(name);
        }
    }

    /// Takes everything out of the directory at `path`, if it is there.
    pub fn clear(&mut self, path: &[u8]) {
        if let Some(at) = self.resolve(path)
            && let Kind::Dir(entries) = &mut self.nodes[at].kind
        {
            entries.clear();
        }
    }

    /// The directory at `path`, made with its parents where there is none, which belong to the
    /// owner of the one they are in. A link on the way is
    /// followed, as `/bin` may be one to `/usr/bin`.
    pub fn make_dir(&mut self, path: &[u8]) -> io::Result<Id> {
        self.walk(path, 0)
    }

    fn walk(&mut self, path: &[u8], depth: u32) -> io::Result<Id> {
        if depth > 16 {
            return Err(invalid(path, "too many links"));
        }
        let mut at = Self::ROOT;
        let mut here = Vec::new();
        for name in parts(path) {
            let Kind::Dir(entries) = &self.nodes[at].kind else {
                return Err(invalid(path, "not a directory"));
            };
            match entries.get(name).copied() {
                Some(next) => match &self.nodes[next].kind {
                    Kind::Link(target) => {
                        let mut full = if target.starts_with(b"/") {
                            Vec::new()
                        } else {
                            here.clone()
                        };
                        full.push(b'/');
                        full.extend_from_slice(target);
                        here = normal(&full);
                        at = self.walk(&here.clone(), depth + 1)?;
                        continue;
                    }
                    _ => at = next,
                },
                None => {
                    let new = self.nodes.len();
                    let Node { uid, gid, .. } = self.nodes[at];
                    self.nodes.push(Node {
                        uid,
                        gid,
                        ..Self::dir(0o755)
                    });
                    self.link(at, name, new);
                    at = new;
                }
            }
            here.push(b'/');
            here.extend_from_slice(name);
        }
        match self.nodes[at].kind {
            Kind::Dir(_) => Ok(at),
            _ => Err(invalid(path, "not a directory")),
        }
    }

    /// Puts `node` at `path`, replacing what is there; a directory keeps its entries.
    pub fn put(&mut self, path: &[u8], node: Node<C>) -> io::Result<Id> {
        let path = normal(path);
        let Some(slash) = path.iter().rposition(|&b| b == b'/') else {
            let Kind::Dir(old) =
                std::mem::replace(&mut self.nodes[Self::ROOT].kind, Kind::Dir(BTreeMap::new()))
            else {
                unreachable!("the root is a directory");
            };
            self.nodes[Self::ROOT] = Node {
                kind: Kind::Dir(old),
                ..node
            };
            return Ok(Self::ROOT);
        };
        let (parent, name) = (self.make_dir(&path[..slash])?, &path[slash + 1..]);
        if name.len() > 255 {
            return Err(invalid(&path, "name too long"));
        }
        let old = match &self.nodes[parent].kind {
            Kind::Dir(entries) => entries.get(name).copied(),
            _ => None,
        };
        if let Some(old) = old
            && let (Kind::Dir(_), Kind::Dir(_)) = (&self.nodes[old].kind, &node.kind)
        {
            let Node {
                mode,
                uid,
                gid,
                mtime,
                ..
            } = node;
            let dir = &mut self.nodes[old];
            (dir.mode, dir.uid, dir.gid, dir.mtime) = (mode, uid, gid, mtime);
            return Ok(old);
        }
        let new = self.nodes.len();
        self.nodes.push(node);
        self.link(parent, name, new);
        Ok(new)
    }

    /// Another name for `target`.
    pub fn hard_link(&mut self, path: &[u8], target: Id) -> io::Result<()> {
        let path = normal(path);
        let slash = path.iter().rposition(|&b| b == b'/');
        let slash = slash.ok_or_else(|| invalid(&path, "not a file"))?;
        if path.len() - slash > 256 {
            return Err(invalid(&path, "name too long"));
        }
        let parent = self.make_dir(&path[..slash])?;
        self.link(parent, &path[slash + 1..], target);
        Ok(())
    }

    fn link(&mut self, parent: Id, name: &[u8], node: Id) {
        if let Kind::Dir(entries) = &mut self.nodes[parent].kind {
            entries.insert(name.to_vec(), node);
        }
    }
}

fn parts(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|&b| b == b'/')
        .filter(|p| !p.is_empty() && *p != b".")
}

/// `/a/b` for `a/./x/../b/`; empty for the root.
fn normal(path: &[u8]) -> Vec<u8> {
    let mut out: Vec<&[u8]> = Vec::new();
    for part in parts(path) {
        if part == b".." {
            out.pop();
        } else {
            out.push(part);
        }
    }
    out.iter().flat_map(|p| [b"/", *p].concat()).collect()
}

fn invalid(path: &[u8], what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{}: {what}", String::from_utf8_lossy(path)),
    )
}

/// The size of a directory with entries of these name lengths.
fn dir_size(names: impl Iterator<Item = usize>) -> u64 {
    let (mut blocks, mut used) = (0, 0);
    for len in names {
        if used + DIRENT + len > BLOCK as usize {
            blocks += 1;
            used = 0;
        }
        used += DIRENT + len;
    }
    blocks * BLOCK + used as u64
}

fn file_type(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => 1,
        S_IFDIR => 2,
        S_IFCHR => 3,
        S_IFBLK => 4,
        S_IFIFO => 5,
        S_IFLNK => 7,
        _ => 0,
    }
}

fn dir_data(entries: &[(&[u8], u64, u8)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = entries;
    while !rest.is_empty() {
        let mut used = 0;
        let n = rest
            .iter()
            .take_while(|(name, ..)| {
                used += DIRENT + name.len();
                used <= BLOCK as usize
            })
            .count();
        let (now, later) = rest.split_at(n);
        let start = out.len();
        let mut name_at = n * DIRENT;
        for (name, nid, kind) in now {
            out.extend(nid.to_le_bytes());
            out.extend((name_at as u16).to_le_bytes());
            out.extend([*kind, 0]);
            name_at += name.len();
        }
        for (name, ..) in now {
            out.extend_from_slice(name);
        }
        if !later.is_empty() {
            out.resize(start + BLOCK as usize, 0);
        }
        rest = later;
    }
    out
}

struct Place {
    nid: u64,
    size: u64,
    /// The end of the contents that is behind the inode.
    inline: u64,
    block: u64,
    parent: Id,
    links: u32,
}

/// Writes the image. `open` gives the contents of a file, of which `size` bytes are read.
pub fn write<'a, C, R: Read>(
    tree: &'a Tree<C>,
    label: &str,
    mut open: impl FnMut(&'a C) -> io::Result<R>,
    out: &mut impl Write,
) -> io::Result<()> {
    // What is reachable, parents first: a replaced file is not.
    let mut order = vec![Tree::<C>::ROOT];
    let mut places: Vec<Option<Place>> = tree.nodes.iter().map(|_| None).collect();
    let place = |parent, links| Place {
        nid: 0,
        size: 0,
        inline: 0,
        block: 0,
        parent,
        links,
    };
    places[Tree::<C>::ROOT] = Some(place(Tree::<C>::ROOT, 2));
    let mut i = 0;
    while i < order.len() {
        let id = order[i];
        i += 1;
        let Kind::Dir(entries) = &tree.nodes[id].kind else {
            continue;
        };
        for &child in entries.values() {
            let dir = matches!(tree.nodes[child].kind, Kind::Dir(_));
            match &mut places[child] {
                Some(seen) => seen.links += 1,
                empty => {
                    *empty = Some(place(id, if dir { 2 } else { 1 }));
                    order.push(child);
                }
            }
            if dir {
                places[id].as_mut().unwrap().links += 1;
            }
        }
    }

    // Where the inodes are.
    let mut at = 0u64;
    for &id in &order {
        let p = places[id].as_mut().unwrap();
        p.size = match &tree.nodes[id].kind {
            Kind::Dir(entries) => {
                let mut names: Vec<&[u8]> = entries.keys().map(|k| &k[..]).collect();
                names.extend([&b"."[..], b".."]);
                names.sort_unstable();
                dir_size(names.iter().map(|n| n.len()))
            }
            Kind::File { size, .. } => *size,
            Kind::Link(target) => target.len() as u64,
            Kind::Device(..) => 0,
        };
        let tail = p.size % BLOCK;
        p.inline = if INODE + tail <= BLOCK { tail } else { 0 };
        let len = INODE + p.inline;
        if at % BLOCK + len > BLOCK {
            at = at.next_multiple_of(BLOCK);
        }
        p.nid = at / SLOT;
        at = (at + len).next_multiple_of(SLOT);
    }
    let meta_blocks = at.div_ceil(BLOCK);

    // Where the contents are.
    let mut block = 1 + meta_blocks;
    for &id in &order {
        let p = places[id].as_mut().unwrap();
        p.block = block;
        block += (p.size - p.inline).div_ceil(BLOCK);
    }
    let blocks = u32::try_from(block).map_err(|_| io::Error::other("the image is too large"))?;

    let mut sb = vec![0; BLOCK as usize];
    {
        let sb = &mut sb[1024..];
        let mut set = |at: usize, bytes: &[u8]| sb[at..at + bytes.len()].copy_from_slice(bytes);
        set(0, &0xe0f5_e1e2u32.to_le_bytes());
        set(12, &[BLOCK.ilog2() as u8]);
        set(16, &(order.len() as u64).to_le_bytes());
        set(36, &blocks.to_le_bytes());
        set(40, &1u32.to_le_bytes());
        set(64, &label.as_bytes()[..label.len().min(16)]);
    }
    out.write_all(&sb)?;

    // Inodes, and the ends of short contents.
    let mut written = 0;
    let mut dirs = BTreeMap::new();
    for (ino, &id) in order.iter().enumerate() {
        let (node, p) = (&tree.nodes[id], places[id].as_ref().unwrap());
        pad(out, &mut written, p.nid * SLOT)?;
        let mut inode = [0; INODE as usize];
        let mut set = |at: usize, bytes: &[u8]| inode[at..at + bytes.len()].copy_from_slice(bytes);
        let layout = if p.inline > 0 { INLINE } else { PLAIN };
        set(0, &(1 | layout << 1).to_le_bytes());
        set(4, &node.mode.to_le_bytes());
        set(8, &p.size.to_le_bytes());
        let u = match node.kind {
            Kind::Device(major, minor) => (minor & 0xff) | major << 8 | (minor & !0xff) << 12,
            _ => p.block as u32,
        };
        set(16, &u.to_le_bytes());
        set(20, &(ino as u32 + 1).to_le_bytes());
        set(24, &node.uid.to_le_bytes());
        set(28, &node.gid.to_le_bytes());
        set(32, &node.mtime.to_le_bytes());
        set(44, &p.links.to_le_bytes());
        out.write_all(&inode)?;
        let start = p.size - p.inline;
        match &node.kind {
            Kind::Dir(entries) => {
                let nid = |id: Id| places[id].as_ref().unwrap().nid;
                let mut all: Vec<(&[u8], u64, u8)> = entries
                    .iter()
                    .map(|(name, &id)| (&name[..], nid(id), file_type(tree.nodes[id].mode)))
                    .collect();
                all.extend([(&b"."[..], p.nid, 2), (b"..", nid(p.parent), 2)]);
                all.sort_unstable();
                let data = dir_data(&all);
                debug_assert_eq!(data.len() as u64, p.size);
                out.write_all(&data[start as usize..])?;
                if start > 0 {
                    dirs.insert(id, data);
                }
            }
            Kind::Link(target) => out.write_all(&target[start as usize..])?,
            Kind::File { content, .. } if p.inline > 0 => {
                let mut from = open(content)?;
                io::copy(&mut (&mut from).take(start), &mut io::sink())?;
                copy(&mut from, p.inline, out)?;
            }
            _ => {}
        }
        written += INODE + p.inline;
    }
    pad(out, &mut written, meta_blocks * BLOCK)?;

    for &id in &order {
        let (node, p) = (&tree.nodes[id], places[id].as_ref().unwrap());
        let len = p.size - p.inline;
        if len == 0 {
            continue;
        }
        match &node.kind {
            Kind::Dir(_) => out.write_all(&dirs[&id][..len as usize])?,
            Kind::Link(target) => out.write_all(&target[..len as usize])?,
            Kind::File { content, .. } => copy(&mut open(content)?, len, out)?,
            Kind::Device(..) => {}
        }
        let mut written = len;
        pad(out, &mut written, len.next_multiple_of(BLOCK))?;
    }
    Ok(())
}

fn copy(from: &mut impl Read, len: u64, out: &mut impl Write) -> io::Result<()> {
    if io::copy(&mut from.take(len), out)? != len {
        return Err(io::Error::other("a file became shorter while it was read"));
    }
    Ok(())
}

fn pad(out: &mut impl Write, written: &mut u64, to: u64) -> io::Result<()> {
    io::copy(&mut io::repeat(0).take(to - *written), out)?;
    *written = to;
    Ok(())
}

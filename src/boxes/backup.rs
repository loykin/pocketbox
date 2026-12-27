//! Backups of boxes: whole boxes, each with its time in its name, in a folder or in S3. One needs
//! nothing but to be copied back. To S3 goes only what is new since the last one from here; the
//! storage takes the rest from that.

use super::qcow2::{is_one, read_or_zeros, write_all};
use super::s3::{Object, S3, element, text};
use super::{Open, hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use wasmtime::{Result, bail, format_err};

/// The storage takes no smaller ones, but for the last, and not more than 10,000.
const PART: u64 = 8 << 20;
const MAX_PARTS: u64 = 9000;
const WORKERS: usize = 8;
/// The object says with this how it was cut and what is in it.
const CONTENT: &str = "x-amz-meta-pocketbox";

/// The day and the time, as 20261225 and 134501.
pub fn utc(time: SystemTime) -> (String, String) {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Years that start in March have the odd day at their end.
    let days = seconds / 86400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (year, month) = match month {
        0..=9 => (year + era * 400, month + 3),
        _ => (year + era * 400 + 1, month - 9),
    };
    let (h, m, s) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    (
        format!("{year:04}{month:02}{day:02}"),
        format!("{h:02}{m:02}{s:02}"),
    )
}

/// As 2026-12-25T13:45:01Z.
pub fn iso(time: SystemTime) -> String {
    let (day, time) = utc(time);
    iso_of(&day, &time)
}

fn iso_of(day: &str, time: &str) -> String {
    let (y, m, d) = (&day[..4], &day[4..6], &day[6..]);
    format!("{y}-{m}-{d}T{}:{}:{}Z", &time[..2], &time[2..4], &time[4..])
}

/// A box as it was, in a file or an object.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Backup {
    /// The file or the object without what is before it: the time and the start of the box's id.
    pub name: String,
    /// Its bytes.
    pub size: u64,
    etag: String,
}

impl Backup {
    fn new(name: &str, size: u64, etag: String) -> Option<Self> {
        let parts: Vec<&str> = name.strip_suffix(".qcow2")?.split('-').collect();
        let digits =
            |text: &str, count| text.len() == count && text.bytes().all(|b| b.is_ascii_hexdigit());
        let [day, time, id] = parts[..] else {
            return None;
        };
        (digits(day, 8) && digits(time, 6) && digits(id, 6)).then(|| Self {
            name: name.into(),
            size,
            etag,
        })
    }

    /// When it was made, as [`iso`] has it.
    pub fn made(&self) -> String {
        iso_of(&self.name[..8], &self.name[9..15])
    }

    fn id(&self) -> &str {
        &self.name[16..22]
    }
}

/// Where the backups of one box are.
enum Place {
    Folder(PathBuf),
    S3 { s3: Box<S3>, start: String },
}

impl Place {
    fn new(text: &str) -> Result<Self> {
        let Some(rest) = text.strip_prefix("s3://") else {
            if text.contains("://") {
                bail!("{text}: backups go to a folder or to s3://BUCKET/…");
            }
            return Ok(Self::Folder(text.into()));
        };
        let (bucket, start) = rest.split_once('/').unwrap_or((rest, ""));
        let start = start.trim_matches('/');
        let start = if start.is_empty() {
            String::new()
        } else {
            format!("{start}/")
        };
        Ok(Self::S3 {
            s3: Box::new(S3::new(bucket)?),
            start,
        })
    }

    /// The oldest first.
    fn list(&mut self) -> Result<Vec<Backup>> {
        let mut found = Vec::new();
        match self {
            Self::Folder(dir) => match std::fs::read_dir(&*dir) {
                Ok(files) => {
                    for file in files {
                        let file = file?;
                        let name = file.file_name();
                        let name = name.to_string_lossy();
                        found.extend(Backup::new(&name, file.metadata()?.len(), String::new()));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => bail!("{}: {e}", dir.display()),
            },
            Self::S3 { s3, start } => {
                for Object { key, size, etag } in s3.list(start)? {
                    let name = key.strip_prefix(&*start).unwrap_or_default();
                    found.extend(Backup::new(name, size, etag));
                }
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    fn delete(&self, backup: &Backup) -> Result<()> {
        match self {
            Self::Folder(dir) => std::fs::remove_file(dir.join(&backup.name))?,
            Self::S3 { s3, start } => {
                s3.request("DELETE", &format!("{start}{}", backup.name), &[], &[], &[])??;
            }
        }
        Ok(())
    }
}

/// How a file is cut, and the hashes of the parts.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Parts {
    size: u64,
    hashes: Vec<String>,
}

impl Parts {
    fn size_for(len: u64) -> u64 {
        PART.max(len.div_ceil(MAX_PARTS).next_multiple_of(1 << 20))
    }

    fn of(file: &File, len: u64, size: u64) -> Result<Self> {
        let count = len.div_ceil(size) as usize;
        let hashes = side_by_side(count, |i| {
            Ok(hex(&Sha256::digest(read_part(file, len, size, i)?)))
        })?;
        Ok(Self { size, hashes })
    }

    /// All of it in short.
    fn content(&self) -> String {
        format!(
            "{}-{}",
            self.size,
            hex(&Sha256::digest(self.hashes.concat()))
        )
    }
}

fn read_part(file: &File, len: u64, size: u64, i: usize) -> io::Result<Vec<u8>> {
    let at = i as u64 * size;
    let mut part = vec![0; size.min(len - at) as usize];
    read_or_zeros(file, &mut part, at)?;
    Ok(part)
}

/// Does all of them, some at a time, until one fails.
fn side_by_side<T: Send>(count: usize, each: impl Fn(usize) -> Result<T> + Sync) -> Result<Vec<T>> {
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let done = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        let work = || -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= count {
                    break;
                }
                let result = each(i).inspect_err(|_| stop.store(true, Ordering::Relaxed))?;
                done.lock().unwrap().insert(i, result);
            }
            Ok(())
        };
        let workers: Vec<_> = (0..WORKERS.min(count)).map(|_| scope.spawn(work)).collect();
        // The last one is not left alone when the first fails.
        let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        results.into_iter().collect::<Result<()>>()
    })?;
    Ok(done.into_inner().unwrap().into_values().collect())
}

/// Is told how many bytes of how many are done, from any thread.
pub type Watch<'a> = dyn Fn(u64, u64) + Sync + 'a;

struct Progress<'a> {
    all: u64,
    done: AtomicU64,
    watch: &'a Watch<'a>,
}

impl<'a> Progress<'a> {
    fn new(all: u64, watch: &'a Watch<'a>) -> Self {
        Self {
            all: all.max(1),
            done: AtomicU64::new(0),
            watch,
        }
    }

    fn add(&self, bytes: u64) {
        let done = self.done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        (self.watch)(done, self.all);
    }
}

/// What this computer knows about the last backup it made at a place.
#[derive(Clone, Serialize, Deserialize)]
struct Last {
    name: String,
    etag: String,
    parts: Parts,
}

fn last_file(s3: &S3, start: &str, id: &str) -> Result<PathBuf> {
    let place = hex(&Sha256::digest(format!("{} {start} {id}", s3.name())));
    let dir = crate::places::data_dir()?.join("backups");
    Ok(dir.join(&place[..32]).with_extension("json"))
}

/// A backup that was just made.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Sent {
    /// Where it is, as [`fetch`](super::fetch) takes it.
    pub to: String,
    /// Its bytes.
    pub size: u64,
    /// How many of them had to be sent: the place had the others from the last one.
    pub sent: u64,
}

/// Puts the box under `place`, into a folder with its name, and deletes all but the last `keep`
/// backups of it there. Says where it is and how much of it had to be sent.
pub fn make(path: &Path, place: &str, keep: Option<usize>, watch: &Watch) -> Result<Sent> {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format_err!("the box needs a name in Unicode"))?;
    let place = place.trim_end_matches(['/', std::path::MAIN_SEPARATOR]);
    if !place.starts_with("s3://") && !Path::new(place).is_dir() {
        // It is not made: a disk may be missing whose folder this is.
        bail!("{place} is not a folder");
    }
    let to = format!("{place}/{name}");
    let mut place = Place::new(&to)?;
    // Until the end nobody else can write to it.
    let open = Open::new(path)?;
    open.close()?;
    let id = &open.id[..6];
    let file = open.disk.file()?;
    let len = file.metadata()?.len();

    let there = place.list()?;
    let name = loop {
        let (day, time) = utc(SystemTime::now());
        let name = format!("{day}-{time}-{id}.qcow2");
        if there.iter().all(|b| b.name != name) {
            break name;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let sent = match &place {
        Place::Folder(dir) => {
            std::fs::create_dir_all(dir)?;
            copy(&file, len, &dir.join(&name))?;
            len
        }
        Place::S3 { s3, start } => {
            let known = last_file(s3, start, &open.id)?;
            let last = std::fs::read(&known).ok();
            let last = last.and_then(|text| serde_json::from_slice::<Last>(&text).ok());
            // It has to be the one it was.
            let last = last.filter(|last| {
                let same = |b: &Backup| b.name == last.name && b.etag == last.etag;
                there.iter().any(same)
            });
            let (last, sent) = upload(s3, start, &name, &file, len, last, watch)?;
            // Without it the next one is sent as a whole.
            let _ = std::fs::create_dir_all(known.parent().unwrap())
                .and_then(|()| std::fs::write(&known, serde_json::to_vec(&last)?));
            sent
        }
    };
    if let Some(keep) = keep {
        let mut ours = place.list()?;
        ours.retain(|b| b.id() == id);
        // The one that was just made stays in any case.
        for old in &ours[..ours.len().saturating_sub(keep.max(1))] {
            place.delete(old)?;
        }
    }
    Ok(Sent {
        to: format!("{to}/{name}"),
        size: len,
        sent,
    })
}

/// Puts a box that stands still, but is open here, into a folder: the copy can be backed up while
/// the box goes on. `path` only says what it is called.
pub fn copy_of(path: &Path, open: &Open, dir: &Path) -> Result<PathBuf> {
    let name = path.file_name();
    let to = dir.join(name.ok_or_else(|| format_err!("the box needs a name"))?);
    // It stays marked as open, which whoever opens the copy sets right.
    unkernel_rs::embedded::Image::flush(&*open.disk)?;
    let file = open.disk.file()?;
    copy(&file, file.metadata()?.len(), &to)?;
    Ok(to)
}

/// Copies `file`, whatever is at its path by now, to one that has its name only when it is
/// complete.
fn copy(file: &File, len: u64, to: &Path) -> Result<()> {
    let folder = match to.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    #[cfg(unix)]
    {
        use std::io::{Seek, SeekFrom};
        use std::os::fd::AsRawFd;
        // The system may do without a copy of the data. On macOS this has the position of `file`.
        (&*file).seek(SeekFrom::Start(0))?;
        let from = format!("/dev/fd/{}", file.as_raw_fd());
        let quick = tempfile::tempdir_in(folder)?;
        let path = quick.path().join("copy");
        if std::fs::copy(from, &path).is_ok_and(|count| count == len) {
            // Nobody may be allowed to write to it.
            File::open(&path)?.sync_all()?;
            tempfile::TempPath::try_from_path(path)?.persist_noclobber(to)?;
            return Ok(());
        }
    }
    let new = tempfile::NamedTempFile::new_in(folder)?;
    let mut part = vec![0; PART as usize];
    for at in (0..len).step_by(part.len()) {
        let part = &mut part[..(len - at).min(PART) as usize];
        read_or_zeros(file, part, at)?;
        write_all(new.as_file(), part, at)?;
    }
    #[cfg(unix)]
    new.as_file()
        .set_permissions(file.metadata()?.permissions())?;
    new.as_file().sync_all()?;
    new.persist_noclobber(to)?;
    Ok(())
}

fn upload(
    s3: &S3,
    start: &str,
    name: &str,
    file: &File,
    len: u64,
    last: Option<Last>,
    watch: &Watch,
) -> Result<(Last, u64)> {
    let key = format!("{start}{name}");
    let parts = Parts::of(file, len, Parts::size_for(len))?;
    let last = last.filter(|last| last.parts.size == parts.size);
    let headers = [(CONTENT, &*parts.content())];
    let answer = text(s3.request("POST", &key, &[("uploads", "")], &headers, &[])??)?;
    let id = element(&answer, "UploadId")
        .ok_or_else(|| format_err!("the storage did not start an upload"))?;
    let (sent, progress) = (AtomicU64::new(0), Progress::new(len, watch));

    let part = |i: usize| -> Result<String> {
        let number = (i + 1).to_string();
        let query = [("partNumber", &*number), ("uploadId", &*id)];
        let (at, end) = (
            i as u64 * parts.size,
            ((i as u64 + 1) * parts.size).min(len),
        );
        if let Some(last) = &last
            && last.parts.hashes.get(i) == Some(&parts.hashes[i])
        {
            let source = s3.copy_source(&format!("{start}{}", last.name));
            let headers = [
                ("x-amz-copy-source", &*source),
                (
                    "x-amz-copy-source-range",
                    &format!("bytes={at}-{}", end - 1),
                ),
                ("x-amz-copy-source-if-match", &last.etag),
            ];
            // Not every storage can, and an error can come with a status that says it went well.
            if let Ok(answer) = s3.request("PUT", &key, &query, &headers, &[])?
                && let Some(etag) = element(&text(answer)?, "ETag")
            {
                progress.add(end - at);
                return Ok(etag);
            }
        }
        let bytes = read_part(file, len, parts.size, i)?;
        let answer = s3.request("PUT", &key, &query, &[], &bytes)??;
        sent.fetch_add(end - at, Ordering::Relaxed);
        progress.add(end - at);
        match answer.header("etag") {
            Some(etag) => Ok(etag.into()),
            None => bail!("the storage did not say what it got"),
        }
    };
    let finish = || -> Result<String> {
        let etags = side_by_side(parts.hashes.len(), part)?;
        let mut list = String::from("<CompleteMultipartUpload>");
        for (i, etag) in etags.iter().enumerate() {
            let number = i + 1;
            list += &format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>");
        }
        list += "</CompleteMultipartUpload>";
        let answer = s3.request("POST", &key, &[("uploadId", &id)], &[], list.as_bytes())??;
        let answer = text(answer)?;
        element(&answer, "ETag").ok_or_else(|| {
            let why = element(&answer, "Message").unwrap_or_default();
            format_err!("the storage did not finish: {}", why.escape_debug())
        })
    };
    let etag = finish().inspect_err(|_| {
        // Parts without an end cost as much as others.
        let _ = s3.request("DELETE", &key, &[("uploadId", &id)], &[], &[]);
    })?;
    let last = Last {
        name: name.into(),
        etag,
        parts,
    };
    Ok((last, sent.into_inner()))
}

pub fn list(place: &str) -> Result<Vec<Backup>> {
    Place::new(place)?.list()
}

/// Gets the backup, or the newest one if `from` is where those of a box are.
pub fn fetch(from: &str, to: Option<PathBuf>, watch: &Watch) -> Result<PathBuf> {
    let from = from.trim_end_matches(['/', std::path::MAIN_SEPARATOR]);
    let split = |text: &str| {
        let (start, end) = text.rsplit_once(['/', std::path::MAIN_SEPARATOR])?;
        Some((start.to_string(), end.to_string()))
    };
    let (dir, wanted) = match split(from) {
        Some((dir, name)) if Backup::new(&name, 0, String::new()).is_some() => (dir, Some(name)),
        _ => (from.to_string(), None),
    };
    let to = match to {
        Some(to) => to,
        None => {
            let name = split(&dir).map_or(dir.clone(), |(_, name)| name);
            format!("{name}.qcow2").into()
        }
    };
    if to.exists() {
        bail!("{} is there already; name another file", to.display());
    }
    let mut place = Place::new(&dir)?;
    let mut there = place.list()?;
    let backup = match wanted {
        Some(name) => there.into_iter().find(|b| b.name == name),
        None => {
            let last = there.pop();
            if let Some(last) = &last
                && there.iter().any(|b| b.id() != last.id())
            {
                bail!("{dir} has backups of different boxes: name one of `pocketbox backup {dir}`");
            }
            last
        }
    };
    let backup = backup.ok_or_else(|| format_err!("there is no backup at {from}"))?;
    let folder = match to.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    match &place {
        Place::Folder(dir) => {
            let path = dir.join(&backup.name);
            let file = File::open(&path)?;
            if !is_one(&path) {
                bail!("{} is damaged", path.display());
            }
            copy(&file, file.metadata()?.len(), &to)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // A backup may be one that nobody is to change, but a box has to be written to.
                let mode = std::fs::metadata(&to)?.permissions().mode();
                std::fs::set_permissions(&to, PermissionsExt::from_mode(mode | 0o200))?;
            }
        }
        Place::S3 { s3, start } => {
            let new = tempfile::NamedTempFile::new_in(folder)?;
            download(
                s3,
                &format!("{start}{}", backup.name),
                &backup,
                new.as_file(),
                watch,
            )?;
            if !is_one(new.path()) {
                bail!("{from} is damaged");
            }
            new.persist_noclobber(&to)?;
        }
    }
    Ok(to)
}

fn download(s3: &S3, key: &str, backup: &Backup, file: &File, watch: &Watch) -> Result<()> {
    let len = backup.size;
    let head = s3.request("HEAD", key, &[], &[], &[])??;
    let content = head.header(CONTENT).map(String::from);
    let size = content
        .as_deref()
        .and_then(|c| c.split('-').next()?.parse().ok())
        .filter(|size| (PART..=1 << 30).contains(size))
        .unwrap_or(PART);
    let progress = Progress::new(len, watch);
    let hashes = side_by_side(len.div_ceil(size) as usize, |i| {
        let at = i as u64 * size;
        let end = (at + size).min(len);
        let range = format!("bytes={at}-{}", end - 1);
        let headers = [("range", &*range), ("if-match", &*backup.etag)];
        let mut tried = 0;
        let bytes = loop {
            let answer = s3.request("GET", key, &[], &headers, &[])??;
            let mut bytes = Vec::with_capacity((end - at) as usize);
            let got = answer.into_reader().take(size + 1).read_to_end(&mut bytes);
            if got.is_ok() && bytes.len() as u64 == end - at {
                break bytes;
            }
            tried += 1;
            if tried == 4 {
                bail!("the storage ended before all was there");
            }
        };
        write_all(file, &bytes, at)?;
        progress.add(end - at);
        Ok(hex(&Sha256::digest(&bytes)))
    })?;
    if content.is_some_and(|c| c != Parts { size, hashes }.content()) {
        bail!("what came is not what was sent");
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_day() {
        for (seconds, day, time) in [
            (0, "19700101", "000000"),
            (951_782_400, "20000229", "000000"),
            (1_798_206_301, "20261225", "134501"),
            (4_107_542_399, "21000228", "235959"),
            (4_107_542_400, "21000301", "000000"),
        ] {
            let said = utc(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
            assert_eq!(said, (day.into(), time.into()));
        }
    }

    #[test]
    fn knows_its_own_files() {
        let is = |name| Backup::new(name, 0, String::new()).is_some();
        assert!(is("20261225-134501-3fa2b1.qcow2"));
        assert!(!is("20261225-134501-3fa2b1.qcow2.tmp"));
        assert!(
            !is("tools.qcow2") && !is("a-b-c.qcow2") && !is("sub/20261225-134501-3fa2b1.qcow2")
        );
    }
}

//! What every driver must do. Each function panics where one does not.

use crate::{Driver, Lock, files};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::time::{Duration, Instant};

/// More than its patience that a driver may take on a busy computer.
const SLACK: Duration = Duration::from_secs(2);

fn open(path: &Path) -> File {
    let mut options = File::options();
    let options = options.read(true).write(true).create(true).truncate(false);
    options.open(path).unwrap()
}

/// `dir` is an empty folder.
pub fn locks(driver: &dyn Driver, dir: &Path) {
    let path = dir.join("locked");
    let (one, two, three) = (open(&path), open(&path), open(&path));
    let lock = |file: &File, how| driver.lock(file, how).expect("it can be found out");

    assert!(lock(&one, Lock::Alone), "nobody has it");
    assert!(!lock(&two, Lock::Alone), "one has it alone");
    assert!(!lock(&two, Lock::Shared), "one has it alone");
    drop(one);
    assert!(lock(&two, Lock::Shared), "it is gone with its handle");
    assert!(lock(&three, Lock::Shared), "many can share it");
    assert!(!lock(&open(&path), Lock::Alone), "two share it");
    drop(two);
    assert!(!lock(&open(&path), Lock::Alone), "one still has it");

    // Threads that end later may have a copy.
    let copy = three.try_clone().unwrap();
    drop(three);
    assert!(!lock(&open(&path), Lock::Alone), "a copy still has it");
    drop(copy);
    assert!(lock(&open(&path), Lock::Alone), "all are gone");
}

/// Finds who listens.
pub fn connects(driver: &dyn Driver) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let found = driver.connect(port, Duration::from_secs(5));
    let mut stream = found
        .expect("it can be found out")
        .expect("somebody listens");
    stream.write_all(b"hello").unwrap();
    drop(stream);
    let mut said = String::new();
    let (mut from, _) = listener.accept().unwrap();
    from.read_to_string(&mut said).unwrap();
    assert_eq!(said, "hello");
}

/// Does not find anybody where nobody is, nor takes longer for that than it may.
pub fn finds_nobody(driver: &dyn Driver) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let (start, patience) = (Instant::now(), Duration::from_secs(1));
    let found = driver.connect(port, patience);
    assert!(!matches!(found, Ok(Some(_))), "nobody listens");
    let took = start.elapsed();
    assert!(took < patience + SLACK, "it took {took:?}");
}

/// Reads and writes anywhere in a file. `dir` is an empty folder.
pub fn reads_and_writes(dir: &Path) {
    let file = open(&dir.join("file"));
    files::write_all_at(&file, b"hello", 3).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 8, "it gets longer");
    let read = |len, at| {
        let mut all = vec![1; len];
        files::read_or_zeros(&file, &mut all, at).unwrap();
        all
    };
    assert_eq!(read(8, 0), b"\0\0\0hello");
    assert_eq!(read(4, 6), b"lo\0\0", "over the end");
    assert_eq!(read(2, 8), [0, 0], "at the end");
    assert_eq!(read(2, 1 << 33), [0, 0], "far after the end");

    let exact = |len, at| {
        let mut all = vec![1; len];
        files::read_exact_at(&file, &mut all, at).map(|()| all)
    };
    assert_eq!(exact(5, 3).unwrap(), b"hello");
    assert_eq!(exact(0, 100).unwrap(), b"");
    for (len, at) in [(6, 3), (1, 8), (1, 1 << 33)] {
        let error = exact(len, at).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{len} at {at}");
    }
}

/// Puts a file in the place of another, or of none. `dir` is an empty folder.
pub fn replaces(dir: &Path) {
    let path = dir.join("file");
    for text in ["one", "two"] {
        let mut new = tempfile::NamedTempFile::new_in(dir).unwrap();
        new.write_all(text.as_bytes()).unwrap();
        files::replace(new, &path, Duration::from_secs(5)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "nothing else");

    // What waiting does not help with fails at once.
    let (start, patience) = (Instant::now(), Duration::from_secs(30));
    let new = tempfile::NamedTempFile::new_in(dir).unwrap();
    let error = files::replace(new, &dir.join("none").join("file"), patience).unwrap_err();
    assert!(!files::is_held(&error), "{error}");
    assert!(start.elapsed() < patience / 2, "it waited");
}

/// What only this user is to have can be made and used by them. `dir` is an empty folder.
pub fn keeps_private(dir: &Path) {
    let folder = dir.join("a").join("b");
    files::create_private_folder(&folder).unwrap();
    files::create_private_folder(&folder).expect("it may be there");
    let mut options = File::options();
    options.write(true).create_new(true);
    let path = folder.join("file");
    let mut file = files::only_mine(&mut options).open(&path).unwrap();
    file.write_all(b"mine").unwrap();
    files::let_owner_write(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
}

/// A quick copy is a whole one, or none. `dir` is an empty folder.
pub fn copies_quickly(dir: &Path) {
    let (from, to) = (open(&dir.join("from")), dir.join("to"));
    files::write_all_at(&from, b"all of it", 0).unwrap();
    if files::copy_quickly(&from, 9, dir, &to).unwrap() {
        assert_eq!(std::fs::read(&to).unwrap(), b"all of it");
        assert!(
            files::copy_quickly(&from, 9, dir, &to).is_err(),
            "it is there"
        );
    } else {
        assert!(!to.exists());
    }
}

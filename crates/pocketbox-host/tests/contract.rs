//! The contract, with the system these tests run on and with the driver for the tests of others.

use pocketbox_host::fake::{Fake, Ports};
use pocketbox_host::{Driver, Lock, System, contract, places};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// On Unix a process that is being started has copies of all handles for a moment, and with them
/// the locks, so whoever looks for those to be gone does not start one meanwhile.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[test]
fn locks() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    contract::locks(&System, dir.path());
    let dir = tempfile::tempdir().unwrap();
    contract::locks(&Fake::new(Ports::Silent), dir.path());
}

#[test]
fn connects() {
    contract::connects(&System);
}

#[test]
fn finds_nobody() {
    contract::finds_nobody(&System);
    contract::finds_nobody(&Fake::new(Ports::Closed));
    contract::finds_nobody(&Fake::new(Ports::Silent));
}

const HELD: &str = "POCKETBOX_HOST_TEST_HELD";

/// Not a test of its own: the process that is killed in the next one.
#[test]
fn holder() {
    let Some(path) = std::env::var_os(HELD) else {
        return;
    };
    let file = File::options().write(true).open(path).unwrap();
    assert!(System.lock(&file, Lock::Alone).unwrap());
    println!("\nheld");
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn a_lock_goes_with_a_process_that_is_killed() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held");
    let file = File::create(&path).unwrap();
    let mut holder = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "holder", "--nocapture"])
        .env(HELD, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(holder.stdout.take().unwrap()).lines();
    let held = lines.any(|line| line.unwrap() == "held");
    let while_it_runs = System.lock(&file, Lock::Alone);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(held, "it did not get the lock");
    assert!(!while_it_runs.unwrap(), "the other process has it");
    // Windows frees what a process had after it ended, and does not say how soon.
    let end = Instant::now() + Duration::from_secs(5);
    while !System.lock(&file, Lock::Alone).unwrap() {
        assert!(Instant::now() < end, "a process that is gone still has it");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn files() {
    for check in [
        contract::reads_and_writes,
        contract::replaces,
        contract::keeps_private,
        contract::copies_quickly,
    ] {
        check(tempfile::tempdir().unwrap().path());
    }
}

#[test]
fn the_user_has_places() {
    assert!(places::home().is_some_and(|dir| dir.is_absolute()));
    assert!(places::data().is_some_and(|dir| dir.is_absolute()));
}

/// Others may not even look.
#[cfg(unix)]
#[test]
fn nobody_else_gets_at_what_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    contract::keeps_private(dir.path());
    let folder = dir.path().join("a").join("b");
    for (path, mode) in [(folder.clone(), 0o700), (folder.join("file"), 0o600)] {
        let has = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(has, mode, "{}", path.display());
    }
}

/// What the CI met on Windows: a file, or an executable that had just run, could not be replaced
/// while another handle was on it. Made here on purpose, as the race itself comes and goes.
#[cfg(windows)]
#[test]
fn a_file_is_replaced_once_the_other_handle_is_gone() {
    use pocketbox_host::files;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.exe");
    std::fs::write(&path, b"old").unwrap();
    // FILE_SHARE_READ and no FILE_SHARE_DELETE, so the file cannot be replaced meanwhile.
    let hold = || {
        let mut options = File::options();
        options.read(true).share_mode(1).open(&path).unwrap()
    };
    let new = || {
        let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        file.write_all(b"new").unwrap();
        file
    };

    // Held for longer than it waits, it stays what it was.
    let held = hold();
    let error = files::replace(new(), &path, Duration::from_millis(100)).unwrap_err();
    assert!(files::is_held(&error), "{error}");
    drop(held);
    assert_eq!(std::fs::read(&path).unwrap(), b"old");

    let held = hold();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    files::replace(new(), &path, Duration::from_secs(5)).expect("it waits for the handle to go");
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}

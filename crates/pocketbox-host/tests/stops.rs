//! What asks a command to end is told to it, twice, and ends it the third time.

use pocketbox_host::terminal::{Signal, listen};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

const TOLD: &str = "POCKETBOX_HOST_TEST_TOLD";
const GRACE: Duration = Duration::from_secs(7);

/// What `ask` is told as.
const NAME: &str = if cfg!(unix) { "TERM" } else { "INT" };

/// Asks this process to end. Not with SIGINT, which shells have ignored in the background.
#[cfg(unix)]
fn ask() {
    // SAFETY: a valid signal, for this process only.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
}

#[cfg(windows)]
fn ask() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    }
    const CTRL_BREAK_EVENT: u32 = 1;
    // SAFETY: it takes numbers. The process has a group of its own, so nobody else hears of it.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, std::process::id()) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

fn told() {
    let (sender, receiver) = channel();
    listen(
        move |signal| sender.send(signal).is_ok(),
        GRACE,
        || (80, 24),
    );
    for _ in 0..2 {
        ask();
        let signal = receiver.recv_timeout(Duration::from_secs(10));
        assert_eq!(signal, Ok(Signal::Stop(NAME, GRACE)));
    }
    println!("told twice");
    ask();
    std::thread::sleep(Duration::from_secs(10));
    println!("still there");
}

fn main() {
    if std::env::var_os(TOLD).is_some() {
        return told();
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env(TOLD, "1").stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        // A console of its own, which is not shown.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let out = command.output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(said.trim(), "told twice", "{errors}");
    assert!(!out.status.success());
    println!("stops: ok, {}", out.status);
}

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

fn pocketbox(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pocketbox"));
    command.args(args);
    command
}

#[test]
fn exec_passes_output_and_status_on() {
    let out = pocketbox(&["exec", "--", "sh", "-c", "uname -m; echo no >&2; exit 5"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(out.stdout, b"aarch64\n");
    assert_eq!(out.stderr, b"no\n");
}

#[test]
fn exec_shows_output_before_the_command_ends() {
    let mut child = pocketbox(&["exec", "--", "sh", "-c", "echo first; sleep 20"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        tx.send(line).unwrap();
    });
    let line = rx.recv_timeout(Duration::from_secs(15));
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(line.unwrap(), "first\n");
}

#[test]
fn a_mounted_folder_keeps_what_the_guest_wrote() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), "in").unwrap();
    let mount = format!("{}:/work", dir.path().display());
    let script = "cat /work/a; echo out > /work/b";
    let out = pocketbox(&["exec", "-m", &mount, "--", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"in");
    assert_eq!(std::fs::read(dir.path().join("b")).unwrap(), b"out\n");
}

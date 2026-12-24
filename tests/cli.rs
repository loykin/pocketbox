use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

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
    let dir = tempfile::tempdir().unwrap();
    let mount = format!("{}:/work", dir.path().display());
    // It only ends well if we see the first line while it runs.
    let script = "echo first; until [ -e /work/seen ]; do sleep 0.1; done; echo second";
    let mut child = pocketbox(&["exec", "-m", &mount, "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut text = String::new();
    out.read_line(&mut text).unwrap();
    std::fs::write(dir.path().join("seen"), "").unwrap();
    out.read_to_string(&mut text).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(text, "first\nsecond\n");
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

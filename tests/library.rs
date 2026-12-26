//! What the command does, by a program that does not end with its box.

use pocketbox::boxes::session::{Command, Event};
use pocketbox::boxes::{self, Open, Plan, Running, Settings, control};
use std::io::{Cursor, Read, empty};
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

fn command(script: &str) -> Command {
    Command {
        program: ["sh", "-c", script].map(String::from).to_vec(),
        user: None,
        cwd: None,
        env: Vec::new(),
        terminal: false,
        stdin: true,
    }
}

fn start(path: &Path, script: &str, resume: bool) -> Running {
    let open = Open::new(path).unwrap();
    let settings = open.settings.clone();
    let plan = Plan {
        settings,
        work: None,
        read_only: false,
        resume,
    };
    Running::start(path, open, plan, command(script), channel::<Event>()).unwrap()
}

fn run(running: &mut Running, input: impl Read + Send + 'static) -> (i32, String) {
    let mut out = Vec::new();
    let mut output = |_: bool, bytes: &[u8]| {
        out.extend(bytes);
        Ok(())
    };
    let code = running
        .run(Box::new(input), &mut output, || (80, 24))
        .unwrap();
    (code, String::from_utf8(out).unwrap())
}

fn new_box(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let settings = Settings {
        mem: Some(256),
        cpus: Some(2),
        ..Settings::default()
    };
    boxes::create(&path, 8 << 30, &settings).unwrap();
    path
}

#[test]
fn boxes_run_side_by_side_and_leave_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["one", "two"].map(|name| new_box(dir.path(), &format!("{name}.qcow2")));

    // Both are there before either runs its command.
    let both = paths
        .each_ref()
        .map(|path| start(path, "read a; echo $a > ~/name; cat ~/name; exit 3", false));
    let said = std::thread::scope(|scope| {
        let runs: Vec<_> = both
            .into_iter()
            .zip(["one\n", "two\n"])
            .map(|(mut running, name)| {
                scope.spawn(move || {
                    let said = run(&mut running, Cursor::new(name));
                    running.end(|| {}).unwrap();
                    said
                })
            })
            .collect();
        runs.into_iter()
            .map(|r| r.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(said, [(3, "one\n".into()), (3, "two\n".into())]);

    // Their files are free at once, and each has what its own box wrote.
    for (path, name) in paths.iter().zip(["one\n", "two\n"]) {
        assert!(!boxes::is_busy(path).unwrap());
        let mut again = start(path, "cat ~/name", false);
        assert_eq!(run(&mut again, empty()), (0, name.into()));
        again.end(|| {}).unwrap();
    }
}

#[test]
fn a_box_is_stopped_paused_and_resumed_in_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "box.qcow2");
    let script = "echo up; read a; echo $a";

    // A pipe that nobody writes to.
    let (silent, _writer) = std::io::pipe().unwrap();
    let mut running = start(&path, script, false);
    let there = path.clone();
    let pause = std::thread::spawn(move || {
        while !control::pause(&there).unwrap() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // It is gone when this returns.
        boxes::paused(&there).unwrap().is_some()
    });
    let mut said = Vec::new();
    let result = running.run(
        Box::new(silent),
        &mut |_, bytes| {
            said.extend(bytes);
            Ok(())
        },
        || (80, 24),
    );
    assert!(result.is_err() && running.is_paused());
    running.end(|| {}).unwrap();
    assert!(pause.join().unwrap());

    let mut running = start(&path, script, true);
    let (code, more) = run(&mut running, Cursor::new("again\n"));
    said.extend(more.bytes());
    assert_eq!((code, &said[..]), (0, &b"up\nagain\n"[..]));
    running.end(|| {}).unwrap();

    let mut running = start(&path, "sleep 100", false);
    let there = path.clone();
    let stop = std::thread::spawn(move || {
        assert!(control::stop(&there, Duration::from_secs(5)).unwrap());
        boxes::is_busy(&there).unwrap()
    });
    let since = Instant::now();
    assert_eq!(run(&mut running, empty()).0, 128 + 15);
    running.end(|| {}).unwrap();
    assert!(!stop.join().unwrap());
    assert!(since.elapsed() < Duration::from_secs(20));
}

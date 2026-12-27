//! What the command does, by a program that does not end with its box.

use pocketbox::boxes::running::{Command, Event, Plan, Running};
use pocketbox::boxes::{self, Open, Settings, State};
use pocketbox::{ErrorKind, Machine};
use std::io::{Cursor, Read, empty};
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

fn command(script: &str) -> Command {
    Command {
        program: ["sh", "-c", script].map(String::from).to_vec(),
        stdin: true,
        ..Command::default()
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

fn is_stopped(path: &Path) -> bool {
    matches!(boxes::state(path).unwrap(), State::Stopped)
}

fn new_box(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let mut settings = Settings::default();
    (settings.mem, settings.cpus) = (Some(256), Some(2));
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
        assert!(is_stopped(path));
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
        assert!(matches!(boxes::state(&there).unwrap(), State::Running(_)));
        boxes::pause(&there).unwrap();
        // It is gone when this returns.
        matches!(boxes::state(&there).unwrap(), State::Paused(_))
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
    assert!(running.is_paused());
    assert_eq!(result.unwrap_err().kind(), ErrorKind::Stopped);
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
        boxes::stop(&there, Duration::from_secs(5)).unwrap();
        is_stopped(&there)
    });
    let since = Instant::now();
    assert_eq!(run(&mut running, empty()).0, 128 + 15);
    running.end(|| {}).unwrap();
    assert!(stop.join().unwrap());
    let again = boxes::stop(&path, Duration::ZERO).unwrap_err();
    assert_eq!(again.kind(), ErrorKind::NotRunning);
    assert!(since.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_plain_machine_runs_commands() {
    let machine = Machine::plain().memory(256).start().unwrap();
    let out = machine.run(["sh", "-c", "echo out; echo err >&2; exit 3"]);
    let out = out.unwrap();
    assert_eq!(
        (out.code, &*out.text(), &*out.errors()),
        (3, "out\n", "err\n")
    );
    assert!(out.success().unwrap_err().to_string().contains("err"));
    assert!(machine.run(["no-such-program"]).is_err());

    let out = machine
        .command(["sh", "-c", "id -un; pwd; echo $A; cat"])
        .user("root")
        .folder("/tmp")
        .env("A", "b c")
        .input(vec![b'x'; 300_000])
        .output()
        .unwrap();
    assert_eq!(
        out.text(),
        format!("root\n/tmp\nb c\n{}", "x".repeat(300_000))
    );

    let since = Instant::now();
    let slow = machine.command(["sleep", "50"]);
    let slow = slow.timeout(Duration::from_millis(300)).output();
    assert_eq!(slow.unwrap_err().kind(), ErrorKind::TimedOut);
    let process = machine.command(["sh", "-c", "echo up; sleep 50"]).spawn();
    let process = process.unwrap();
    while process.text() != "up\n" {
        std::thread::sleep(Duration::from_millis(5));
    }
    process.stop(Duration::from_secs(5));
    assert_eq!(process.wait().unwrap().code, 128 + 15);
    assert!(since.elapsed() < Duration::from_secs(20));
    let never = machine.wait_for(["false"], Duration::from_millis(200));
    assert_eq!(never.unwrap_err().kind(), ErrorKind::TimedOut);
    // There is no network that was not asked for.
    let links = machine.run(["ls", "/sys/class/net"]).unwrap().text();
    assert!(!links.contains("eth0"), "{links}");

    // Its output as it comes.
    let process = machine
        .command(["sh", "-c", "echo a; sleep 0.3; echo b; echo c >&2; exit 4"])
        .spawn()
        .unwrap();
    let (mut said, mut piece) = (Vec::new(), [0; 1]);
    while process.read(&mut piece) != 0 {
        said.extend(piece);
    }
    assert_eq!(said, b"a\nb\n");
    let end = process.wait().unwrap();
    assert_eq!((end.code, &*end.text(), &*end.errors()), (4, "", "c\n"));

    // Another thread stops it, and whoever waits is told.
    let process = machine.command(["sleep", "50"]).spawn().unwrap();
    let since = Instant::now();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| machine.run(["sleep", "50"]));
        let wait = scope.spawn(|| process.wait());
        std::thread::sleep(Duration::from_millis(300));
        machine.stop().unwrap();
        for result in [run.join().unwrap(), wait.join().unwrap()] {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Stopped);
        }
    });
    assert!(since.elapsed() < Duration::from_secs(10));
    assert!(machine.run(["true"]).is_err());
}

#[test]
fn temporary_machines_share_a_box_and_leave_it_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "web.qcow2");
    let made = Machine::open(&path).start().unwrap();
    made.run(["sh", "-c", "mkdir ~/web; echo hello > ~/web/a"])
        .unwrap()
        .success()
        .unwrap();
    // While one can change it, nobody else has it.
    let other = Machine::open(&path).temporary().start().err().unwrap();
    assert_eq!(other.kind(), ErrorKind::Busy);
    let files = made.run(["ls", "/home/user"]).unwrap().text();
    made.stop().unwrap();
    let before = std::fs::read(&path).unwrap();

    std::thread::scope(|scope| {
        for i in 0..3 {
            let path = &path;
            scope.spawn(move || {
                let machine = Machine::open(path).temporary().publish(8080);
                let machine = machine.start().unwrap();
                let change = format!(
                    "echo {i} >> ~/web/a; head -c 20000000 /dev/urandom > ~/big; \
                     sync; echo 3 | sudo tee /proc/sys/vm/drop_caches; md5sum < ~/big > ~/sum; \
                     sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'; md5sum < ~/big | cmp - ~/sum"
                );
                machine
                    .run(["sh", "-c", &change])
                    .unwrap()
                    .success()
                    .unwrap();
                let long = Duration::from_secs(20);
                assert!(
                    machine
                        .wait_for_port(8080, Duration::from_millis(200))
                        .is_err()
                );
                let serve = "while true; do cat ~/web/a | nc -l -p 8080; done";
                let _server = machine.command(["sh", "-c", serve]).spawn().unwrap();
                machine.wait_for_port(8080, long).unwrap();
                let port = machine.port(8080).unwrap();
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream.set_read_timeout(Some(long)).unwrap();
                let mut said = String::new();
                stream.read_to_string(&mut said).unwrap();
                assert_eq!(said, format!("hello\n{i}\n"));
                assert!(machine.port(80).is_err());
            });
        }
    });
    assert!(std::fs::read(&path).unwrap() == before);

    let again = Machine::open(&path).start().unwrap();
    assert_eq!(again.run(["ls", "/home/user"]).unwrap().text(), files);
    again.stop().unwrap();
    assert!(is_stopped(&path));
}

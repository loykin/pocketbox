//! What the command does, by a program that does not end with its box.

use pocketbox::boxes::running::{Command, Event, Plan, Running};
use pocketbox::boxes::{self, Open, Settings, State};
use pocketbox::{ErrorKind, Machine, Process};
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

#[test]
fn a_machine_makes_its_box_and_keeps_snapshots_and_backups_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made.qcow2");
    let small = || Machine::open(&path).memory(256).cpus(2);
    let ports = dir.path().join("ports.qcow2");
    let made = Machine::open(&ports).publish(80).publish_at(18080, 8080);
    let _ = made.create(8 << 30).unwrap();
    let settings = Open::new(&ports).unwrap().settings.clone();
    assert_eq!(settings.publish, ["18080:8080"]);
    std::fs::remove_file(ports).unwrap();
    let made = small().allow_host("example.org").create(8 << 30).unwrap();
    assert!(small().create(8 << 30).is_err());
    assert!(Machine::plain().create(8 << 30).is_err());
    let settings = Open::new(&path).unwrap().settings.clone();
    assert_eq!((settings.mem, settings.cpus), (Some(256), Some(2)));
    assert_eq!(settings.allow_hosts, ["example.org"]);

    let machine = made.start().unwrap();
    let write = |text: &str| {
        let script = format!("echo {text} > ~/a");
        let done = machine.run(["sh", "-c", &script]).unwrap();
        done.success().unwrap();
    };
    write("one");
    machine.snapshot("first").unwrap();
    assert!(machine.snapshot("first").is_err());
    write("two");
    let place = dir.path().join("backups");
    std::fs::create_dir(&place).unwrap();
    let place = place.to_str().unwrap();
    let sent = machine.backup(place, Some(1), &|_, _| {}).unwrap();
    // It goes on, and what comes later is not in there.
    write("three");
    let again = machine.backup(place, Some(1), &|_, _| {}).unwrap();
    assert_ne!(sent.to, again.to);
    let there = boxes::backups(&format!("{place}/made")).unwrap();
    assert_eq!(there.len(), 1);
    write("four");
    machine.stop().unwrap();
    assert!(
        machine
            .snapshot("late")
            .is_err_and(|e| e.kind() == ErrorKind::Stopped)
    );
    // Nothing is left of the copies.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);

    let says = |path: &Path| {
        let machine = Machine::open(path).trust().temporary().start().unwrap();
        assert!(machine.snapshot("no").is_err() && machine.pause().is_err());
        machine.run(["cat", "/home/user/a"]).unwrap().text()
    };
    assert_eq!(says(&path), "four\n");
    let copy = dir.path().join("copy.qcow2");
    boxes::fetch(&again.to, Some(copy.clone()), &|_, _| {}).unwrap();
    assert_eq!(says(&copy), "three\n");
    let open = Open::new(&path).unwrap();
    assert_eq!(open.snapshots()[0].name, "first");
    open.restore("first").unwrap();
    open.close().unwrap();
    drop(open);
    assert_eq!(says(&path), "one\n");
}

#[test]
fn a_paused_machine_goes_on_with_its_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "db.qcow2");
    let long = Duration::from_secs(20);
    let ask = |machine: &Machine| {
        let port = machine.port(7000).unwrap();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(long)).unwrap();
        let mut said = String::new();
        stream.read_to_string(&mut said).unwrap();
        said
    };
    // It says how often it was asked, which it has in its memory only.
    let serve = "i=0; while true; do i=$((i+1)); echo $i | nc -l -p 7000 >/dev/null; echo $i; done";
    let machine = Machine::open(&path).publish(7000).start().unwrap();
    let server = machine.command(["sh", "-c", serve]).spawn().unwrap();
    let ends = machine.command(["sh", "-c", "echo up; sleep 2; echo down; exit 7"]);
    let ends = ends.spawn().unwrap();
    let mut first = [0; 3];
    assert_eq!(ends.read(&mut first), 3);
    machine.run(["true"]).unwrap();
    machine.wait_for_port(7000, long).unwrap();
    assert_eq!(ask(&machine), "1\n");

    std::thread::scope(|scope| {
        let waits = scope.spawn(|| server.wait());
        machine.pause().unwrap();
        assert_eq!(
            waits.join().unwrap().unwrap_err().kind(),
            ErrorKind::Stopped
        );
    });
    assert_eq!(server.text(), "1\n");
    assert_eq!(machine.pause().unwrap_err().kind(), ErrorKind::Stopped);
    match boxes::state(&path).unwrap() {
        State::Paused(info) => assert!(info.machine && info.publish == ["0:7000"]),
        other => panic!("{other:?}"),
    }
    let refused = Machine::open(&path).start().err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::Paused);
    assert!(Machine::open(&path).resume().memory(300).start().is_err());

    // Many go on from the same moment, and it stays.
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let machine = Machine::open(&path).temporary().resume().start().unwrap();
                machine.wait_for_port(7000, long).unwrap();
                assert_eq!(ask(&machine), "2\n");
                machine.run(["sh", "-c", "echo x > ~/x; sync"]).unwrap();
            });
        }
    });
    let machine = Machine::open(&path).resume().start().unwrap();
    let resumed = machine.resumed();
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[0].command(), ["sh", "-c", serve]);
    let end = resumed[1].wait().unwrap();
    assert_eq!((end.code, &*end.text()), (7, "down\n"));
    machine.wait_for_port(7000, long).unwrap();
    assert_eq!(ask(&machine), "2\n");
    let now = machine.run(["date", "+%s"]).unwrap().text();
    let ours = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    assert!(ours.abs_diff(now.trim().parse().unwrap()) < 5);
    assert!(
        !machine
            .run(["cat", "/home/user/x"])
            .unwrap()
            .stderr
            .is_empty()
    );
    // Twice, with one command less.
    machine.pause().unwrap();
    let machine = Machine::open(&path).resume().start().unwrap();
    assert_eq!(machine.resumed().len(), 1);
    machine.wait_for_port(7000, long).unwrap();
    assert_eq!(ask(&machine), "3\n");
    machine.stop().unwrap();
    assert!(is_stopped(&path));

    let machine = Machine::open(&path).start().unwrap();
    // Input that nobody takes cannot go on elsewhere.
    // It runs for much longer than a pause tries, and has all that fits when that begins.
    let stuck = machine.command(["sh", "-c", "echo up; exec sleep 100"]);
    let stuck = stuck.input(vec![0; 10 << 20]).spawn().unwrap();
    assert_eq!(stuck.read(&mut first), 3);
    std::thread::sleep(Duration::from_millis(500));
    assert!(machine.pause().is_err());
    assert_eq!(machine.run(["echo", "on"]).unwrap().text(), "on\n");
    stuck.kill();
    let _ = stuck.wait();
    machine.pause().unwrap();
    let machine = Machine::open(&path).anew().start().unwrap();
    assert!(machine.resumed().is_empty());
    machine.stop().unwrap();
    assert!(is_stopped(&path));
}

#[test]
fn boxes_are_made_at_the_same_time() {
    let dir = tempfile::tempdir().unwrap();
    let sums: Vec<String> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..6)
            .map(|i| {
                let path = dir.path().join(format!("{i}.qcow2"));
                scope.spawn(move || {
                    let made = Machine::open(&path).memory(256).allow_host("example.org");
                    let _ = made.create(8 << 30).unwrap();
                    let open = Open::new(&path).unwrap();
                    assert!(open.not_allowed(&open.settings).unwrap().is_empty());
                    drop(open);
                    let machine = Machine::open(&path).temporary().start().unwrap();
                    let sum = "find /bin /sbin /etc /lib /usr -xdev -type f | sort | xargs md5sum";
                    let sum = machine.run(["sh", "-c", &format!("({sum}) 2>&1 | md5sum")]);
                    sum.unwrap().success().unwrap().text()
                })
            })
            .collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    assert!(sums.iter().all(|sum| *sum == sums[0]), "{sums:?}");
}

#[test]
fn a_command_that_does_not_take_its_input_can_be_ended() {
    let machine = Machine::plain().memory(256).start().unwrap();
    let much = || vec![b'a'; 4 << 20];
    let begin = |script: &str| {
        let process = machine.command(["sh", "-c", script]).input(much()).spawn();
        let process = process.unwrap();
        while process.text().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        process
    };
    let soon = Duration::from_secs(10);
    let killed = begin("echo up; exec sleep 100");
    killed.kill();
    let ended = killed.wait_timeout(soon).unwrap().expect("it still runs");
    assert_eq!(ended.code, 128 + 9);
    // It is asked first, and has its time to end.
    let asked = begin("trap 'exit 9' TERM; echo up; while :; do sleep 0.1; done");
    asked.stop(Duration::from_secs(60));
    let ended = asked.wait_timeout(soon).unwrap().expect("it still runs");
    assert_eq!(ended.code, 9);
    let deaf = begin("trap '' TERM; echo up; while :; do sleep 0.1; done");
    deaf.stop(Duration::from_millis(300));
    let ended = deaf.wait_timeout(soon).unwrap().expect("it still runs");
    assert_eq!(ended.code, 128 + 9);

    let start = std::time::Instant::now();
    let slow = machine.command(["sleep", "100"]).input(much());
    let error = slow.timeout(Duration::from_millis(300)).output();
    assert_eq!(error.unwrap_err().kind(), ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(4));
    let left = machine.run(["pgrep", "sleep"]).unwrap();
    assert_eq!(left.text(), "");
}

#[test]
fn a_command_gets_input_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "a.qcow2");
    let machine = Machine::open(&path).start().unwrap();
    let line = |process: &Process| {
        let (mut line, mut piece) = (Vec::new(), [0; 1]);
        while !line.ends_with(b"\n") && process.read(&mut piece) != 0 {
            line.extend(piece);
        }
        String::from_utf8(line).unwrap()
    };
    let talk = "while read a; do echo \"got $a\"; done; echo over; exit 3";
    let begin = || machine.command(["sh", "-c", talk]).open_input();
    let process = begin().input("one\n").spawn().unwrap();
    assert_eq!(line(&process), "got one\n");
    // An answer to each, before the next.
    for word in ["two", "three"] {
        process.write(format!("{word}\n").as_bytes()).unwrap();
        assert_eq!(line(&process), format!("got {word}\n"));
    }
    process.close_input();
    assert!(process.write(b"late\n").is_err());
    let end = process.wait().unwrap();
    assert_eq!((end.code, &*end.text()), (3, "over\n"));
    assert!(process.write(b"later\n").is_err());

    // Much more than there is room for, to one that takes it, and to one that does not.
    let much = vec![b'x'; 3_000_000];
    let count = machine.command(["wc", "-c"]).open_input().spawn().unwrap();
    count.write(&much).unwrap();
    count.close_input();
    assert_eq!(count.wait().unwrap().text().trim(), "3000000");
    let deaf = machine
        .command(["sh", "-c", "read a; echo \"$a\"; exec sleep 100"])
        .open_input()
        .spawn()
        .unwrap();
    let long = Duration::from_secs(10);
    std::thread::scope(|scope| {
        let write = scope.spawn(|| {
            deaf.write(b"ready\n").unwrap();
            // A write can finish in the buffers before the kill takes effect.
            while deaf.write(&much).is_ok() {}
        });
        assert_eq!(line(&deaf), "ready\n");
        deaf.kill();
        let end = deaf.wait_timeout(long).unwrap().expect("it still runs");
        assert_eq!(end.code, 128 + 9);
        assert!(deaf.write(b"late").is_err());
        write.join().unwrap();
    });
    // Nobody can write to these any more.
    assert_eq!(begin().output().unwrap().text(), "over\n");
    let left = "cat > /dev/null; touch /tmp/left";
    drop(machine.command(["sh", "-c", left]).open_input().spawn());
    machine.wait_for(["test", "-e", "/tmp/left"], long).unwrap();
    let none = machine.command(["sleep", "1"]).spawn().unwrap();
    assert!(none.write(b"x").is_err());

    // It goes on with the box.
    let process = begin().spawn().unwrap();
    process.write(b"before\n").unwrap();
    machine.pause().unwrap();
    let error = process.write(b"x\n").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Stopped);
    let first = process.text();
    let machine = Machine::open(&path).resume().start().unwrap();
    let resumed = machine.resumed();
    let again = resumed
        .iter()
        .find(|p| p.command().last().unwrap() == talk)
        .unwrap();
    again.write(b"after\n").unwrap();
    again.close_input();
    let end = again.wait().unwrap();
    let all = first + &end.text();
    assert_eq!((end.code, &*all), (3, "got before\ngot after\nover\n"));
    machine.stop().unwrap();
}

#[test]
fn names_that_are_not_there_are_told_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "a.qcow2");
    let soon = |machine: &Machine| {
        let since = Instant::now();
        let look = machine.run(["getent", "hosts", "blocked.example.com"]);
        assert_ne!(look.unwrap().code, 0);
        assert!(since.elapsed() < Duration::from_secs(3), "{since:?}");
        machine.run(["cat", "/etc/resolv.conf"]).unwrap().text()
    };
    let start = |start: pocketbox::machine::Start| start.start().unwrap();
    let plain = soon(&start(Machine::plain().memory(256)));
    assert!(plain.contains("timeout:0"), "{plain}");
    let none = soon(&start(Machine::open(&path)));
    let some = soon(&start(Machine::open(&path).allow_host("example.org")));
    let ports = soon(&start(Machine::open(&path).publish(80)));
    assert!(some.contains("nameserver") && ports == some, "{some}");
    // What the network left in the box is no good without one.
    let machine = start(Machine::open(&path));
    assert_eq!(soon(&machine), none);
    // What a user wrote is.
    let write = "echo 'nameserver 127.0.0.1' | sudo tee /etc/resolv.conf";
    machine.run(["sh", "-c", write]).unwrap().success().unwrap();
    machine.stop().unwrap();
    let machine = start(Machine::open(&path));
    let there = machine.run(["cat", "/etc/resolv.conf"]).unwrap().text();
    assert_eq!(there, "nameserver 127.0.0.1\n");
}

#[test]
fn what_the_host_has_in_etc_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "a.qcow2");
    let etc = dir.path().join("etc");
    std::fs::create_dir(&etc).unwrap();
    let file = etc.join("resolv.conf");
    for start in [Machine::plain().memory(256), Machine::open(&path)] {
        let text = "nameserver 10.0.2.3\n";
        std::fs::write(&file, text).unwrap();
        let machine = start.clone().share(&etc, "/etc").start().unwrap();
        machine.stop().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        // Nor is there one that was not.
        std::fs::remove_file(&file).unwrap();
        let machine = start.share(&etc, "/etc").start().unwrap();
        machine.stop().unwrap();
        assert!(!file.exists());
    }
}

// Windows does not let anybody rename a file that is open.
#[cfg(unix)]
#[test]
fn a_backup_is_of_the_box_that_runs_whatever_its_name_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "a.qcow2");
    let machine = Machine::open(&path).start().unwrap();
    machine.snapshot("original").unwrap();
    std::fs::rename(&path, dir.path().join("moved.qcow2")).unwrap();
    new_box(dir.path(), "a.qcow2");
    let place = dir.path().join("backups");
    std::fs::create_dir(&place).unwrap();
    let sent = machine.backup(place.to_str().unwrap(), None, &|_, _| {});
    let copy = dir.path().join("copy.qcow2");
    boxes::fetch(&sent.unwrap().to, Some(copy.clone()), &|_, _| {}).unwrap();
    let snapshots = Open::new(&copy).unwrap().snapshots();
    assert!(snapshots.len() == 1 && snapshots[0].name == "original");
    machine.stop().unwrap();

    // The last one stays, and one that nobody may change can be a box again.
    use std::os::unix::fs::PermissionsExt;
    let sent = boxes::backup(&copy, place.to_str().unwrap(), Some(0), &|_, _| {}).unwrap();
    std::fs::set_permissions(&sent.to, PermissionsExt::from_mode(0o444)).unwrap();
    let again = dir.path().join("again.qcow2");
    boxes::fetch(&sent.to, Some(again.clone()), &|_, _| {}).unwrap();
    Machine::open(again).start().unwrap().stop().unwrap();
}

#[test]
fn whoever_stops_a_machine_waits_until_it_is_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_box(dir.path(), "a.qcow2");
    for _ in 0..3 {
        let machine = Machine::open(&path).start().unwrap();
        // Who looks has the file for a moment.
        let look = std::sync::Mutex::new(());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    machine.stop().unwrap();
                    let _one = look.lock().unwrap();
                    assert!(is_stopped(&path));
                });
            }
        });
    }
}

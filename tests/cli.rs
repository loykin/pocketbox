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
fn the_guest_has_as_many_cpus_on_every_host() {
    let out = pocketbox(&["exec", "--", "nproc"]).output().unwrap();
    assert_eq!(out.stdout, b"4\n");
    let out = pocketbox(&["exec", "--cpus", "1", "--", "nproc"])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"1\n");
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

#[test]
fn a_pack_has_what_was_added_and_can_be_packed_again() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    let run = |exe: &str, args: &[&str]| {
        let out = Command::new(exe).args(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    };
    std::fs::create_dir_all(dir.path().join("tool/sub")).unwrap();
    std::fs::write(dir.path().join("tool/run"), "#!/bin/sh\necho \"tool $*\"\n").unwrap();
    // Short, longer than a block, and of whole blocks.
    for (name, len) in [("a", 5), ("b", 200_001), ("c", 8192)] {
        std::fs::write(dir.path().join("tool/sub").join(name), "z".repeat(len)).unwrap();
    }
    #[cfg(unix)]
    std::fs::set_permissions(
        dir.path().join("tool/run"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    let (first, second) = (at("first.exe"), at("second.exe"));
    let add = format!("{}:/opt/tool", at("tool"));
    // Enough names for a directory of several blocks.
    let many = "mkdir /srv/many; cd /srv/many; for i in $(seq 1000); do echo $i > number-$i; done; \
                ln number-1 same; ln -s number-2 link";
    run(
        env!("CARGO_BIN_EXE_pocketbox"),
        &[
            "pack",
            "-o",
            &first,
            "--add",
            &add,
            "--run",
            many,
            "--",
            "exec",
            "--",
            "/opt/tool/run",
            "one",
        ],
    );
    assert_eq!(run(&first, &["two"]), "tool one two\n");
    let look = "cd /opt/tool/sub; wc -c a b c | awk '{print $1}' | tr '\\n' ' '; tr -d z < b; \
                cd /srv/many; ls | wc -l; cat number-1000 same link; stat -c %h same; \
                id -un; ls -ld /home/user | awk '{print $3}'";
    let seen = run(&first, &["--pocketbox", "exec", "--", "sh", "-c", look]);
    assert_eq!(
        seen,
        "5 200001 8192 208198 1002\n1000\n1\n2\n2\nuser\nuser\n"
    );

    let args = [
        "--pocketbox",
        "pack",
        "-o",
        &second,
        "--run",
        "echo 2 > /etc/second",
    ];
    run(&first, &args);
    let look = ["exec", "--", "sh", "-c", "cat /etc/second; /opt/tool/run"];
    assert_eq!(run(&second, &look), "2\ntool \n");
}

#[test]
fn recipes_share_a_base_and_what_was_built() {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let base = "output = 'base.exe'\nrun = ['head -c 16 /dev/urandom | md5sum > /etc/stamp']\n";
    std::fs::write(path("base.toml"), base).unwrap();
    std::fs::write(path("tool"), "from the host\n").unwrap();
    std::fs::write(
        path("pocketbox.toml"),
        "output = 'agent.exe'\nfrom = 'base.exe'\nadd = ['tool:/opt/tool']\n\
         [start]\ncommand = ['cat', '/etc/stamp']\nwork = '/work'\nstate = 'agent.state'\n",
    )
    .unwrap();
    let pack = |args: &[&str]| {
        let out = pocketbox(&["pack"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{args:?}: {err}");
        err
    };
    let run = |exe: &str, args: &[&str]| {
        let out = Command::new(path(exe))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{exe} {args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    };
    let packs = cache.path().display().to_string();
    let base = ["-f", "base.toml", "--cache-dir", &packs];
    let stamp = |exe| run(exe, &["--pocketbox", "exec", "--", "cat", "/etc/stamp"]);

    assert!(!pack(&base).contains("there already"));
    let first = stamp("base.exe");
    assert!(pack(&base).contains("there already"));
    assert_eq!(stamp("base.exe"), first);

    pack(&["--cache-dir", &packs]);
    let seen = run("agent.exe", &["/opt/tool", "/work/tool"]);
    assert_eq!(seen, format!("{first}from the host\nfrom the host\n"));
    assert!(path("agent.state").exists());

    assert!(!pack(&[&base[..], &["--refresh"]].concat()).contains("there already"));
    assert_ne!(stamp("base.exe"), first);
}

#[test]
fn our_engine_runs_the_guest_where_the_host_allows() {
    let out = pocketbox(&["exec", "--", "true"])
        .env_remove("POCKETBOX_JIT")
        .env("POCKETBOX_STATS", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.contains("direct JIT: "),
        pocketbox_cpu::supported(),
        "{err}"
    );
}

#[test]
fn licenses_are_told_by_the_executable_itself() {
    let out = pocketbox(&["licenses"]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("MIT License") && text.contains("GPL-2.0-only"));
}

#[test]
fn private_folders_stay_with_the_user_of_the_executable() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    std::fs::create_dir_all(dir.path().join("other")).unwrap();
    let (box_, moved) = (at("box.exe"), at("other/box.exe"));
    let start = [
        "exec",
        "--disk",
        "{dir}/box.state",
        "--private",
        "/home/user/.config/agent",
        "--",
        "sh",
        "-c",
    ];
    let out = pocketbox(&["pack", "-o", &box_, "--"])
        .args(start)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = |exe: &str, script: &str| {
        let out = Command::new(exe)
            .arg(script)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{script}: {err}");
        String::from_utf8(out.stdout).unwrap()
    };
    // As programs replace such a file, and next to it something of the state.
    run(
        &box_,
        "cd ~/.config && echo work > note && cd agent && umask 077 && echo hunter2 > new && \
         mv new login && sync",
    );
    let look = "cd ~/.config; cat note agent/login 2>/dev/null; true";
    assert_eq!(run(&box_, look), "work\nhunter2\n");

    // Databases need what only a disk has, and a disk one system at a time.
    run(&box_, "grep ' /home/user/.config/agent ext4 ' /proc/mounts");
    let mut first = Command::new(&box_)
        .arg("echo up; sleep 60")
        .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut up = [0; 3];
    std::io::Read::read_exact(first.stdout.as_mut().unwrap(), &mut up).unwrap();
    let second = Command::new(&box_)
        .arg("true")
        .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
        .output()
        .unwrap();
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("in use by another run"));

    // The state does not have it, and somebody else's copy does not get it.
    let state = at("box.state");
    let under = "ls -A /home/user/.config/agent; cat /home/user/.config/note";
    let out = pocketbox(&["exec", "--disk", &state, "--", "sh", "-c", under])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"work\n");
    std::fs::rename(&box_, &moved).unwrap();
    std::fs::rename(at("box.state"), at("other/box.state")).unwrap();
    assert_eq!(run(&moved, look), "work\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir.path().join("data/private")), 0o700);
    }
}

#[test]
fn one_run_at_a_time_writes_to_a_disk() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("new/box.state").display().to_string();
    let with = |more: &[&str], script: &str| {
        let mut args = vec!["exec", "--disk", disk.as_str()];
        args.extend(more);
        args.extend(["--", "sh", "-c", script]);
        pocketbox(&args)
    };
    let mut first = with(&[], "echo kept > ~/note; sync; echo up; sleep 60")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut up = [0; 3];
    std::io::Read::read_exact(first.stdout.as_mut().unwrap(), &mut up).unwrap();
    let second = with(&[], "echo no").output().unwrap();
    // One that keeps its changes to itself can start meanwhile.
    let aside = with(&["--disk-snapshot"], "echo yes").output().unwrap();
    // Even a run that was killed gives it back.
    first.kill().unwrap();
    first.wait().unwrap();
    let third = with(&[], "cat ~/note").output().unwrap();

    assert!(!second.status.success() && second.stdout.is_empty());
    assert!(String::from_utf8_lossy(&second.stderr).contains("in use by another run"));
    assert_eq!(aside.stdout, b"yes\n");
    assert_eq!(third.stdout, b"kept\n");

    let lab = pocketbox(&["lab", "--nodes", "2", "--disk", &disk])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&lab.stderr).contains("cannot all write"));
}

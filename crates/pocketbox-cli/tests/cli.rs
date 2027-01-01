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

/// A program for x86-64 that says so and ends with 7, with the path of a loader if it wants one.
fn x86_program(loader: Option<&str>) -> Vec<u8> {
    let code = b"\xb8\x01\0\0\0\xbf\x01\0\0\0\x48\x8d\x35\x13\0\0\0\xba\x04\0\0\0\x0f\x05\
        \xb8\x3c\0\0\0\xbf\x07\0\0\0\x0f\x05x86\n";
    let loader = loader.map(|path| format!("{path}\0")).unwrap_or_default();
    let headers = if loader.is_empty() { 1 } else { 2 };
    let at = 64 + 56 * headers;
    let (start, size) = (at + loader.len(), at + loader.len() + code.len());
    let base = 0x40_0000;
    let mut file = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0\x3e\0\x01\0\0\0".to_vec();
    for number in [base + start, 64, 0] {
        file.extend((number as u64).to_le_bytes());
    }
    file.extend([0, 0, 0, 0, 64, 0, 56, 0, headers as u8, 0, 0, 0, 0, 0, 0, 0]);
    let mut header = |kind: u32, from: usize, size: usize, align: usize| {
        file.extend(kind.to_le_bytes());
        file.extend(5_u32.to_le_bytes());
        for number in [from, base + from, base + from, size, size, align] {
            file.extend((number as u64).to_le_bytes());
        }
    };
    if headers == 2 {
        header(3, at, loader.len(), 1);
    }
    header(1, 0, size, 0x1000);
    file.extend(loader.as_bytes());
    file.extend(code);
    file
}

#[test]
fn programs_for_x86_64_run() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("static"), x86_program(None)).unwrap();
    for (name, loader) in [
        ("musl", "/lib/ld-musl-x86_64.so.1"),
        ("glibc", "/lib64/ld-linux-x86-64.so.2"),
    ] {
        std::fs::write(dir.path().join(name), x86_program(Some(loader))).unwrap();
    }
    let mount = format!("{}:/work", dir.path().display());
    let script = "cp /work/* /tmp; chmod +x /tmp/*; /tmp/static; echo $?; sudo /tmp/static; echo $?
        /tmp/musl; echo $?; /tmp/glibc; echo $?";
    let out = pocketbox(&["exec", "-m", &mount, "--", "sh", "-c", script])
        .output()
        .unwrap();
    // Without a network it says what is missing.
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.stdout, b"x86\n7\nx86\n7\n126\n126\n", "{said}");
    assert!(said.contains("needs the x86_64 libraries"), "{said}");
}

#[test]
fn exec_drains_large_pipes_on_smp() {
    // Keep the real unbounded poll in kwtty. Repeatedly fill and drain
    // both pipes while the producer and the relay run on different CPUs.
    let script = "for i in 1 2 3 4; do
        yes 0123456789abcde | head -c 1000000
        yes fedcba987654321 | head -c 1000000 >&2
    done";
    let out = pocketbox(&["exec", "--cpus", "4", "--", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", out.status);
    assert_eq!(out.stdout.len(), 4_000_000);
    assert_eq!(out.stderr.len(), 4_000_000);
    assert!(out.stdout.chunks(16).all(|s| s == b"0123456789abcde\n"));
    assert!(out.stderr.chunks(16).all(|s| s == b"fedcba987654321\n"));
}

#[test]
fn smp_balances_new_processes_from_the_first_command() {
    let script = r#"
        set -e
        cat /sys/module/kernel/parameters/kw_fork_local
        for worker in 1 2 3 4; do
            ( for i in 1 2 3 4 5 6 7 8; do /bin/true; done
              echo "$worker" ) &
        done
        wait
    "#;
    let out = pocketbox(&["exec", "--cpus", "4", "--", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(out.status.success());
    let output = String::from_utf8(out.stdout).unwrap();
    let mut lines = output.lines();
    assert_eq!(lines.next(), Some("0"));
    let mut workers: Vec<_> = lines.collect();
    workers.sort_unstable();
    assert_eq!(workers, ["1", "2", "3", "4"]);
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
fn a_mounted_folder_can_have_many_files() {
    let dir = tempfile::tempdir().unwrap();
    for folder in 0..20 {
        let folder = dir.path().join(folder.to_string());
        std::fs::create_dir(&folder).unwrap();
        for file in 0..100 {
            std::fs::write(folder.join(file.to_string()), "in\n").unwrap();
        }
    }
    let mount = format!("{}:/work", dir.path().display());
    let script = "cd /work; cat */* | wc -l; cp -r . /tmp/copy; cat /tmp/copy/*/* | wc -l; \
                  mv 3 new; rm -r 4 5; find . -type f | wc -l; cat new/99";
    let out = pocketbox(&["exec", "-m", &mount, "--", "sh", "-c", script])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    let out = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out, "2000\n2000\n1800\nin\n");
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

/// A cache without results of `pack`, but with the same verified guest as other tests.
fn new_cache() -> tempfile::TempDir {
    let cache = tempfile::tempdir().unwrap();
    let version = format!("v{}", unkernel_rs::DEFAULT_UNKERNEL_VERSION);
    assert!(
        pocketbox(&["embed-files", "--offline"])
            .arg(cache.path().join(version))
            .status()
            .unwrap()
            .success()
    );
    cache
}

#[test]
fn it_says_why_the_first_start_takes_long() {
    let cache = new_cache();
    let run = || {
        let mut exec = pocketbox(&["exec", "--", "true"]);
        let out = exec.env("POCKETBOX_CACHE_DIR", cache.path()).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let first = run();
    assert!(first.contains("compiling the Linux kernel"), "{first}");
    assert_eq!(run(), "");
}

#[test]
fn recipes_share_a_base_and_what_was_built() {
    let dir = tempfile::tempdir().unwrap();
    let cache = new_cache();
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

/// An image as `docker save` writes it, with the plain Linux and what is in `config`.
fn save_image(path: &std::path::Path, config: &str) {
    let files = "cd / && tar -cf - bin etc home lib root sbin usr var";
    let out = pocketbox(&["exec", "-u", "root", "--", "sh", "-c", files])
        .output()
        .unwrap();
    assert!(out.status.success());
    let list = r#"[{"Config": "config.json", "Layers": ["0/layer.tar"]}]"#;
    let mut tar = tar::Builder::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("0/layer.tar", &out.stdout[..]),
        ("config.json", config.as_bytes()),
        ("manifest.json", list.as_bytes()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, data).unwrap();
    }
    tar.finish().unwrap();
}

#[test]
fn steps_on_an_image_run_again_from_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let cache = new_cache();
    let path = |name: &str| dir.path().join(name);
    let write = |name: &str, text: &str| std::fs::write(path(name), text).unwrap();
    let config = |arch: &str| {
        format!(
            r#"{{"architecture": "{arch}", "config": {{
                "Env": ["PATH=/opt/bin:/usr/bin:/bin", "GREET=it's me"], "User": "4321",
                "WorkingDir": "/srv/app", "Entrypoint": ["sh", "-c"], "Cmd": ["cat out"]}}}}"#
        )
    };
    save_image(&path("image.tar"), &config("arm64"));
    std::fs::create_dir_all(path("src/deep")).unwrap();
    write("src/deep/a", "a\n");
    write("src/old", "old\n");
    write("one", "one\n");
    let recipe = |last: &str| {
        let text = format!(
            r#"
            output = "app.exe"
            from = "image.tar"
            env = {{ MORE = "more" }}
            steps = [
                {{ copy = "one", to = "." }},
                {{ run = "date +%s%N > first; echo $GREET $MORE $(id -un) $(pwd) > out" }},
                {{ copy = "src", to = "to", exclude = ["old"] }},
                {{ run = "{last}" }},
            ]
            [start]
            "#
        );
        write("pocketbox.toml", &text);
    };
    let pack = |code: i32| {
        let out = pocketbox(&["pack", "-f"])
            .arg(path("pocketbox.toml"))
            .arg("--cache-dir")
            .arg(cache.path())
            .output()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(code), "{err}");
        err
    };
    let run = |args: &[&str]| {
        let out = Command::new(path("app.exe")).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let look = "cat first; cat one to/deep/a; ls to; id -u; pwd; echo $PATH $GREET $MORE";
    let look = ["--pocketbox", "exec", "--", "sh", "-c", look];

    recipe("cat to/deep/a >> out");
    let said = pack(0);
    assert!(!said.contains("done already"), "{said}");
    // What the image starts.
    assert_eq!(run(&[]), "it's me more root /srv/app\na\n");
    let before = run(&look);
    let (first, rest) = before.split_once('\n').unwrap();
    let env = "/opt/bin:/usr/bin:/bin it's me more";
    assert_eq!(rest, format!("one\na\ndeep\n4321\n/srv/app\n{env}\n"));

    let said = pack(0);
    assert!(said.contains("All steps were done already"), "{said}");
    // It is left out, so nothing changes.
    write("src/old", "older\n");
    let said = pack(0);
    assert!(said.contains("All steps were done already"), "{said}");

    write("src/deep/a", "b\n");
    let said = pack(0);
    assert!(said.contains("2 of 4 steps were done already"), "{said}");
    assert_eq!(run(&[]), "it's me more root /srv/app\nb\n");
    assert!(run(&look).starts_with(&format!("{first}\none\nb\n")));

    recipe("exit 7");
    let said = pack(7);
    assert!(said.contains("3 of 4 steps were done already"), "{said}");
    recipe("echo last >> out");
    let said = pack(0);
    assert!(said.contains("3 of 4 steps were done already"), "{said}");
    assert_eq!(run(&[]), "it's me more root /srv/app\nlast\n");

    // A box made with it is used the same way, by any pocketbox.
    let file = path("a.qcow2").display().to_string();
    run(&["--pocketbox", "new", &file]);
    let out = pocketbox(&[
        "open",
        &file,
        "--no-work",
        "--",
        "sh",
        "-c",
        "cat out; echo $MORE; id -u",
    ])
    .output()
    .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out, "it's me more root /srv/app\nlast\nmore\n4321\n");

    // Without a user it is root, in a box too.
    let plain = r#"{"architecture": "arm64", "config": {"Cmd": ["id", "-u"]}}"#;
    save_image(&path("image.tar"), plain);
    let text = "output = 'app.exe'\nfrom = 'image.tar'\n[start]\n";
    write("pocketbox.toml", text);
    pack(0);
    assert_eq!(run(&[]), "0\n");
    let file = path("b.qcow2").display().to_string();
    run(&["--pocketbox", "new", &file]);
    let out = pocketbox(&["open", &file, "--no-work", "--", "id", "-u"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "0\n");

    save_image(&path("image.tar"), &config("amd64"));
    let said = pack(1);
    assert!(said.contains("the image is for amd64"), "{said}");
}

/// What the host lends to the commands of a pack is not for those who get the executable, and the
/// next one that is made without it does not have what came of it.
#[test]
fn a_pack_has_nothing_of_the_folders_mounted_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let cache = new_cache();
    let path = |name: &str| dir.path().join(name);
    std::fs::create_dir_all(path("lent/sub")).unwrap();
    std::fs::write(path("lent/of-the-host"), "secret\n").unwrap();
    // On one that has files, with a space, one in another, and by a link.
    let lent = path("lent").display().to_string();
    let mounts = [
        "/work:ro",
        "/etc/apk:ro",
        "/srv/a b",
        "/srv/a b/sub",
        "/var/run/lent",
        "/opt/x:ro",
    ];
    let mounts = mounts.map(|to| format!("{lent}:{to}"));
    // A command may show it elsewhere, too. If it could not, this would be no test of that.
    let command = "if test -f /work/of-the-host; then echo lent > /result && mkdir -p /srv/again && \
                   mount --bind /work /srv/again && test -f /srv/again/of-the-host; \
                   else echo none > /result; fi";
    let steps = format!(
        "output = 'app.exe'\nsteps = [{{ run = '{command}' }}]\n[start]\ncommand = ['sh']\n"
    );
    std::fs::write(path("steps.toml"), steps).unwrap();
    let run = format!("output = 'app.exe'\nrun = ['{command}']\n[start]\ncommand = ['sh']\n");
    std::fs::write(path("run.toml"), run).unwrap();

    // Results, and when each was last used: the one for which that is longest ago is forgotten first.
    let kept = || {
        let all = std::fs::read_dir(cache.path().join("packs")).unwrap();
        let all = all.map(|entry| entry.unwrap().path());
        let all = all.filter(|path| path.extension().is_some_and(|e| e == "tar"));
        let used = |path: std::path::PathBuf| (path.metadata().unwrap().modified().unwrap(), path);
        let mut all: Vec<_> = all.map(used).collect();
        all.sort();
        all
    };
    for recipe in ["steps.toml", "run.toml"] {
        let pack = |with: &[String]| {
            let mut command = pocketbox(&["pack", "-f", recipe, "--cache-dir"]);
            command.arg(cache.path()).current_dir(dir.path());
            for mount in with {
                command.args(["--mount", mount]);
            }
            let out = command.output().unwrap();
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "{recipe}: {err}");
            let look = "cat /result; find / -xdev -name of-the-host; ls /etc/apk/world";
            let out = Command::new(path("app.exe"))
                .args(["--pocketbox", "exec", "--", "sh", "-c", look])
                .output()
                .unwrap();
            (err, String::from_utf8(out.stdout).unwrap())
        };
        let (_, seen) = pack(&mounts);
        assert_eq!(seen, "lent\n/etc/apk/world\n", "{recipe}");
        let (said, seen) = pack(&[]);
        assert_eq!(seen, "none\n/etc/apk/world\n", "{recipe}: {said}");
        assert!(!said.contains("already"), "{recipe}: {said}");
        // That one is kept, whatever is made with a folder in between.
        let before = kept();
        assert!(!before.is_empty());
        assert_eq!(pack(&mounts).1, "lent\n/etc/apk/world\n", "{recipe}");
        assert_eq!(kept(), before, "{recipe}: it was not used");
        let (said, seen) = pack(&[]);
        assert_eq!(seen, "none\n/etc/apk/world\n", "{recipe}: {said}");
        assert!(said.contains("already"), "{recipe}: {said}");
    }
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

#[test]
fn a_box_is_one_file_that_goes_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("host.txt"), "from the host\n").unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    let (first, copy) = (at("a.qcow2"), at("b.qcow2"));
    // Every computer has its own data directory.
    let on = |computer: &str, args: &[&str]| {
        let out = pocketbox(args)
            .current_dir(&work)
            .env("POCKETBOX_DATA_DIR", dir.path().join(computer))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (
            out.status.code().unwrap(),
            text(&out.stdout),
            text(&out.stderr),
        )
    };
    let (code, _, err) = on("one", &["new", &first, "--allow-host", "example.com"]);
    assert_eq!(code, 0, "{err}");
    assert_ne!(on("one", &["new", &first]).0, 0, "one is there already");
    assert!(std::fs::metadata(&first).unwrap().len() < 32 << 20);

    let script = "cat host.txt; echo box > made; echo kept > ~/note; \
                  echo tool | sudo tee /usr/bin/tool; exit 7";
    let (code, out, err) = on("one", &[&first, "sh", "-c", script]);
    assert_eq!((code, out.as_str()), (7, "from the host\ntool\n"), "{err}");
    assert_eq!(std::fs::read(work.join("made")).unwrap(), b"box\n");

    std::fs::copy(&first, &copy).unwrap();
    let look = ["cat", "/home/user/note", "/usr/bin/tool"];
    let (code, _, err) = on("two", &[&[&copy[..]], &look[..]].concat());
    assert!(code != 0 && err.contains("example.com"), "{err}");
    assert_eq!(on("two", &["set", &copy, "--trust", "--mem", "256"]).0, 0);
    let (_, out, err) = on("two", &[&[&copy[..]], &look[..]].concat());
    assert_eq!(out, "kept\ntool\n", "{err}");

    let who = ["open", "--user", "root", &copy, "id", "-un"];
    assert_eq!(on("two", &who).1, "root\n");

    // They have nothing in common any more.
    on("two", &[&copy, "sh", "-c", "echo other > ~/note"]);
    assert_eq!(
        on("one", &[&[&first[..]], &look[..]].concat()).1,
        "kept\ntool\n"
    );

    let (code, _, err) = on("one", &[&first, "--read-only", "touch", "new"]);
    assert!(code != 0 && err.contains("Read-only"), "{err}");
    let (_, _, err) = on("one", &[&at("none.qcow2")]);
    assert!(err.contains("pocketbox new"), "{err}");
}

#[test]
fn a_box_survives_being_killed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.qcow2").display().to_string();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command.env("POCKETBOX_DATA_DIR", dir.path().join("data"));
        command
    };
    assert!(run(&["new", &file]).status().unwrap().success());
    let busy = "cat ~/n; echo $0 > ~/n; sync; echo; echo up; \
                while :; do dd if=/dev/urandom of=$HOME/$((RANDOM % 9)) bs=64k count=9; sync; done";
    for round in 0..4 {
        let mut child = run(&[&file, "--no-work", "sh", "-c", busy, &round.to_string()])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut said = String::new();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        while !said.ends_with("up\n") {
            assert_ne!(std::io::BufRead::read_line(&mut out, &mut said).unwrap(), 0);
        }
        std::thread::sleep(std::time::Duration::from_millis(round * 130));
        let second = run(&["snapshot", &file]).output().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(String::from_utf8_lossy(&second.stderr).contains("in use by another run"));
        if round > 0 {
            assert_eq!(said, format!("{}\n\nup\n", round - 1));
        }
    }
}

/// Windows does not let anybody rename a box that runs.
#[cfg(unix)]
#[test]
fn a_box_that_was_renamed_leaves_the_next_one_alone() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .current_dir(&dir)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"));
        command
    };
    let say = |args: &[&str]| {
        let out = run(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let start = || {
        let script = ["a.qcow2", "--no-work", "sh", "-c", "echo up; sleep 60"];
        let mut child = run(&script);
        let mut child = child.stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut up = [0; 3];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut up).unwrap();
        Killed(child)
    };
    say(&["new", "a.qcow2"]);
    let mut first = start();
    std::fs::rename(dir.path().join("a.qcow2"), dir.path().join("b.qcow2")).unwrap();
    say(&["new", "a.qcow2"]);
    let _second = start();
    let pid = first.0.id().to_string();
    let end = Command::new("kill").arg(pid).status().unwrap();
    assert!(end.success());
    first.0.wait().unwrap();
    assert!(say(&["status", "a.qcow2"]).starts_with("running"));
    say(&["stop", "a.qcow2"]);
    assert!(say(&["status", "a.qcow2"]).starts_with("stopped"));
}

#[test]
fn a_box_goes_on_on_another_computer() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let [one, two] = ["one", "two"].map(|name| dir.path().join(name));
    for dir in [&one, &two] {
        std::fs::create_dir(dir).unwrap();
    }
    let run = |home: &std::path::Path, args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .current_dir(home)
            .env("POCKETBOX_DATA_DIR", home.join("data"))
            .stdin(Stdio::null());
        command
    };
    let say = |home: &std::path::Path, args: &[&str]| {
        let out = run(home, args).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    };
    let state = |home: &std::path::Path| -> serde_json::Value {
        let said = say(home, &["status", "a.qcow2", "--json"]).1;
        serde_json::from_str::<serde_json::Value>(&said).unwrap()["state"].clone()
    };
    let start = |home: &std::path::Path, args: &[&str]| {
        let mut child = run(home, args).stdout(Stdio::piped()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        (child, out)
    };
    let end = |mut child: Child, mut out: BufReader<_>| {
        let mut rest = String::new();
        out.read_to_string(&mut rest).unwrap();
        (child.wait().unwrap().code(), rest)
    };
    assert_eq!(say(&one, &["new", "a.qcow2"]).0, 0);
    assert_eq!(say(&one, &["pause", "a.qcow2"]).0, 1);
    assert_eq!(say(&one, &["resume", "a.qcow2"]).0, 125);

    // It has a variable, a file in memory, one in the box and one of the host that is open.
    let script = "i=0; exec 3>/work/log; echo kept > /tmp/f; echo disk > ~/f; \
                  while [ ! -e /tmp/end ]; do i=$((i+1)); echo $i; echo $i >&3; sleep 0.05; done; \
                  cat /tmp/f ~/f; exit 7";
    let (child, mut out) = start(&one, &["a.qcow2", "-w", ".", "sh", "-c", script]);
    let mut said = String::new();
    out.read_line(&mut said).unwrap();
    let paused = say(&one, &["pause", "a.qcow2"]);
    assert_eq!(paused.0, 0, "{}", paused.2);
    let (code, rest) = end(child, out);
    assert_eq!(code, Some(128 + 19));
    said += &rest;
    assert_eq!(state(&one), "paused");
    // Neither a command nor a stop throws away what it was doing.
    assert_eq!(say(&one, &["a.qcow2", "true"]).0, 125);
    assert_eq!(say(&one, &["stop", "a.qcow2"]).0, 0);
    assert_eq!(state(&one), "paused");

    for name in ["a.qcow2", "log"] {
        std::fs::copy(one.join(name), two.join(name)).unwrap();
    }
    let (child, mut out) = start(&two, &["resume", "a.qcow2", "-w", "."]);
    out.read_line(&mut said).unwrap();
    assert_eq!(state(&two), "running");
    let clock = say(&two, &["a.qcow2", "sh", "-c", "date +%s; touch /tmp/end"]);
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    let clock: u64 = clock.1.trim().parse().unwrap();
    assert!(clock.abs_diff(now.as_secs()) < 10);
    let (code, rest) = end(child, out);
    said += &rest;
    assert_eq!(code, Some(7));
    // Nothing is missing, and nothing there twice.
    let log = std::fs::read_to_string(two.join("log")).unwrap();
    let count = log.lines().count();
    let expected: String = (1..=count).map(|i| format!("{i}\n")).collect();
    assert_eq!(log, expected);
    assert_eq!(said, expected + "kept\ndisk\n");
    assert_eq!(state(&two), "stopped");

    // The one that was copied can start without all that.
    let anew = ["open", "--anew", "a.qcow2", "--no-work", "sh", "-c"];
    let anew = say(&one, &[&anew[..], &["ls /tmp; cat ~/f"]].concat());
    assert_eq!((anew.0, &anew.1[..]), (0, "disk\n"), "{}", anew.2);
    assert_eq!(state(&one), "stopped");
}

/// A server ends with its test, also when that fails.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

/// Agents send many short commands to a box that runs. None may wait for its file, which the run has:
/// this is measured against `status`, which only asks the run.
#[test]
fn a_box_that_runs_takes_commands_at_once() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .current_dir(&dir)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .stdin(Stdio::null());
        command
    };
    assert!(run(&["new", "a.qcow2"]).status().unwrap().success());
    let mut first = run(&["a.qcow2", "--no-work", "sh", "-c", "echo up; sleep 60"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut up = [0; 3];
    std::io::Read::read_exact(first.stdout.as_mut().unwrap(), &mut up).unwrap();
    // The fastest of some, as the computer may be busy.
    let fastest = |args: &[&str]| {
        let times = (0..10).map(|_| {
            let start = Instant::now();
            let out = run(args).output().unwrap();
            let errors = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {errors}");
            start.elapsed()
        });
        times.min().unwrap()
    };
    let asks = fastest(&["status", "a.qcow2"]);
    let runs = fastest(&["a.qcow2", "--no-work", "true"]);
    assert!(run(&["stop", "a.qcow2"]).status().unwrap().success());
    first.wait().unwrap();
    assert!(
        runs < asks + Duration::from_millis(100),
        "a command took {runs:?}, status {asks:?}"
    );
}

/// Nobody is asked about a run that was killed: nobody is there to answer, and a system may take
/// long to say so.
#[test]
fn nobody_asks_a_run_that_was_killed() {
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .current_dir(&dir)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .stdin(Stdio::null());
        command
    };
    let said = |args: &[&str]| {
        let out = run(args).output().unwrap();
        let errors = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?}: {errors}");
        (String::from_utf8(out.stdout).unwrap(), errors)
    };
    let doors = || -> Vec<_> {
        let all = std::fs::read_dir(dir.path().join("data/running")).unwrap();
        all.map(|door| door.unwrap().path()).collect()
    };
    // Who would ask there is noticed, however fast or slow the computer is.
    let listens = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listens.set_nonblocking(true).unwrap();
    assert!(run(&["new", "a.qcow2"]).status().unwrap().success());
    for ask in ["status", "stop", "open"] {
        let mut first = run(&["a.qcow2", "--no-work", "sh", "-c", "echo up; sleep 60"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut up = [0; 3];
        std::io::Read::read_exact(first.stdout.as_mut().unwrap(), &mut up).unwrap();
        assert!(said(&["status", "a.qcow2"]).0.starts_with("running"));
        first.kill().unwrap();
        first.wait().unwrap();

        let left = doors();
        assert_eq!(left.len(), 1, "it could not delete that");
        let mut door: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&left[0]).unwrap()).unwrap();
        assert!(door["port"].is_u64(), "{door}");
        door["port"] = listens.local_addr().unwrap().port().into();
        std::fs::write(&left[0], door.to_string()).unwrap();

        match ask {
            "status" => assert_eq!(said(&[ask, "a.qcow2"]).0.trim(), "stopped"),
            "stop" => {
                let (_, errors) = said(&[ask, "a.qcow2"]);
                assert!(errors.contains("is not running"), "{errors}");
            }
            // And it is as good as before.
            _ => {
                let (out, _) = said(&[ask, "a.qcow2", "--no-work", "--", "echo", "again"]);
                assert_eq!(out, "again\n");
            }
        }
        let asked = listens.accept().map(|_| ()).map_err(|e| e.kind());
        assert_eq!(asked, Err(std::io::ErrorKind::WouldBlock), "{ask} asked");
        assert!(doors().is_empty(), "{ask} left it");
    }
}

#[test]
fn a_server_answers_after_a_pause() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    // One that is free, and given back at once.
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let port = free.unwrap().port();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .current_dir(&dir)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .stdin(Stdio::null());
        command
    };
    let ask = || {
        // Windows asks a closed port again for a while, and has been seen to wait forever for that.
        let address = ([127, 0, 0, 1], port).into();
        let mut to = TcpStream::connect_timeout(&address, Duration::from_secs(1)).ok()?;
        to.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        to.write_all(b"hello\n").ok()?;
        let mut said = String::new();
        to.read_to_string(&mut said).ok()?;
        Some(said)
    };
    let wait = || {
        let end = Instant::now() + Duration::from_secs(20);
        while ask().as_deref() != Some("hello\n") {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let published = format!("{port}:80");
    let new = run(&["new", "a.qcow2", "-p", &published]).status().unwrap();
    assert!(new.success());
    let server = "echo 'read a; echo $a' > /tmp/s; echo up; exec sudo nc -lk -p 80 -e sh /tmp/s";
    let first = run(&["a.qcow2", "--no-work", "sh", "-c", server])
        .stdout(Stdio::piped())
        .spawn();
    let mut first = Killed(first.unwrap());
    let mut line = String::new();
    BufReader::new(first.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    wait();
    (0..20).for_each(|_| assert_eq!(ask().as_deref(), Some("hello\n")));
    assert!(run(&["pause", "a.qcow2"]).status().unwrap().success());
    assert_eq!(first.0.wait().unwrap().code(), Some(128 + 19));
    // The guest still knows the connections from before, and new ones may look the same.
    let mut second = Killed(run(&["resume", "a.qcow2"]).spawn().unwrap());
    wait();
    (0..40).for_each(|i| assert_eq!(ask().as_deref(), Some("hello\n"), "{i}"));
    assert!(run(&["stop", "a.qcow2"]).status().unwrap().success());
    second.0.wait().unwrap();
}

#[test]
fn a_box_that_runs_can_be_reached() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.qcow2").display().to_string();
    let run = |args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .env("SECRET", "for one run")
            .stdin(Stdio::null());
        command
    };
    let say = |args: &[&str]| {
        let out = run(args).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    };
    let status = || -> serde_json::Value {
        serde_json::from_str(&say(&["status", &file, "--json"]).1).unwrap()
    };
    let start = |script: &str| {
        let mut command = run(&[&file, "--no-work", "sh", "-c", script]);
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert_eq!(line, "up\n");
        (child, out)
    };
    assert_eq!(say(&["new", &file]).0, 0);
    assert_eq!(status(), serde_json::json!({ "state": "stopped" }));
    assert_eq!(say(&["stop", &file]).0, 0);

    // Errors of ours are not those of the command.
    assert_eq!(say(&[&file, "nosuch"]).0, 127);
    assert_eq!(say(&[&file, "/etc/passwd"]).0, 126);
    assert_eq!(say(&[&file, "--nosuch", "true"]).0, 125);
    assert_eq!(say(&[&file, "-e", "NOSUCH", "true"]).0, 125);
    assert_eq!(say(&["snapshot", "nosuch.qcow2"]).0, 1);

    let (mut server, mut out) =
        start("trap 'echo saved > ~/end; exit 3' TERM; echo up; while :; do sleep 0.1; done");
    let now = status();
    assert_eq!(
        (&now["state"], &now["pid"]),
        (&"running".into(), &server.id().into())
    );
    let (code, said, _) = say(&[
        &file,
        "-e",
        "SECRET",
        "sh",
        "-c",
        "echo $SECRET; ps; exit 4",
    ]);
    assert!(
        code == 4 && said.starts_with("for one run\n") && said.contains("trap"),
        "{said}"
    );
    assert_eq!(say(&[&file, "--mem", "512", "true"]).0, 125);
    let mut other = run(&[&file, "sleep", "600"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(say(&["stop", &file]).0, 0);
    assert_eq!(server.wait().unwrap().code(), Some(3));
    assert_eq!(other.wait().unwrap().code(), Some(128 + 15));
    assert_eq!(out.read_line(&mut String::new()).unwrap(), 0);
    assert_eq!(status()["state"], "stopped");
    // The variable was for one run.
    let (_, said, _) = say(&[&file, "sh", "-c", "cat ~/end; echo $SECRET"]);
    assert_eq!(said, "saved\n\n");

    // The box is there as long as somebody has a command in it.
    let (mut first, _out) = start("echo up; sleep 0.5; exit 1");
    let second = say(&[&file, "sh", "-c", "sleep 1.5; echo still"]);
    assert_eq!((second.0, &second.1[..]), (0, "still\n"));
    assert_eq!(first.wait().unwrap().code(), Some(1));

    // One that does not want to end.
    let (mut deaf, _out) = start("trap '' TERM; echo up; while :; do sleep 0.1; done");
    assert_eq!(say(&["stop", &file, "-t", "1"]).0, 0);
    assert_eq!(deaf.wait().unwrap().code(), Some(128 + 9));

    // Those that never take their input, ours and that of somebody else.
    let much = dir.path().join("much");
    std::fs::write(&much, vec![b'a'; 4 << 20]).unwrap();
    let begin = || {
        let mut command = run(&[
            &file,
            "--no-work",
            "-i",
            "sh",
            "-c",
            "echo up; exec sleep 600",
        ]);
        command.stdin(std::fs::File::open(&much).unwrap());
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut String::new()).unwrap();
        (child, out)
    };
    let mut both = [begin(), begin()];
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(say(&["stop", &file, "-t", "60"]).0, 0);
    for (child, _) in &mut both {
        assert_eq!(child.wait().unwrap().code(), Some(128 + 15));
    }

    // Nobody reads what it says, such as after `| head`.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let unread = run(&["status", &file]).stdout(writer).output().unwrap();
    assert_eq!(
        (unread.status.code(), &unread.stderr[..]),
        (Some(0), &b""[..])
    );

    #[cfg(unix)]
    {
        let (mut server, _out) =
            start("trap 'echo term > ~/end; exit 0' TERM; echo up; while :; do sleep 0.1; done");
        let id = server.id().to_string();
        assert!(Command::new("kill").arg(id).status().unwrap().success());
        assert_eq!(server.wait().unwrap().code(), Some(0));
        assert_eq!(say(&[&file, "sh", "-c", "cat ~/end"]).1, "term\n");
    }

    assert_eq!(say(&["snapshot", &file, "one"]).0, 0);
    let list: serde_json::Value =
        serde_json::from_str(&say(&["snapshot", &file, "--json"]).1).unwrap();
    assert_eq!(list[0]["name"], "one");

    // One of a version to come.
    let mut bytes = std::fs::read(&file).unwrap();
    let at = bytes
        .windows(10)
        .position(|w| w == b"\"format\":1")
        .unwrap();
    bytes[at + 9] = b'9';
    std::fs::write(&file, bytes).unwrap();
    let (code, _, said) = say(&[&file, "true"]);
    assert!(code == 125 && said.contains("newer pocketbox"), "{said}");
}

#[test]
fn a_box_can_be_a_server() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.qcow2").display().to_string();
    let run = |computer: &str, args: &[&str]| {
        let mut command = pocketbox(args);
        command
            .env("POCKETBOX_DATA_DIR", dir.path().join(computer))
            .stdin(std::process::Stdio::null());
        command
    };
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let spec = format!("{port}:80");
    assert!(run("one", &["new", &file]).status().unwrap().success());
    assert!(
        !run("one", &["set", &file, "-p", "80"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        run("one", &["set", &file, "-p", &spec])
            .status()
            .unwrap()
            .success()
    );

    // On another computer it does not open ports by itself.
    let other = run("two", &[&file, "true"]).output().unwrap();
    let said = String::from_utf8_lossy(&other.stderr);
    assert!(!other.status.success() && said.contains(&spec), "{said}");

    // `nc` has nearly no queue: most of those who come at once have to ask again.
    let serve = "echo '#!/bin/sh' > /tmp/s; echo 'read a; echo you said $a' >> /tmp/s; \
                 chmod +x /tmp/s; echo up; exec sudo nc -lk -p 80 -e /tmp/s";
    let mut server = run("one", &[&file, "--no-work", "sh", "-c", serve])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut up = [0; 3];
    server.stdout.as_mut().unwrap().read_exact(&mut up).unwrap();
    // It is listening a moment after it said so.
    let ask = move |text: &str| -> std::io::Result<String> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        writeln!(stream, "{text}")?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer)
    };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while ask("?").ok().as_deref() != Some("you said ?\n") {
        assert!(std::time::Instant::now() < end, "nobody answers");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let clients: Vec<_> = (0..8)
        .map(|client| {
            std::thread::spawn(move || {
                for i in 0..15 {
                    let text = format!("{client} {i}");
                    assert_eq!(ask(&text).unwrap(), format!("you said {text}\n"));
                }
            })
        })
        .collect();
    let all_well = clients.into_iter().all(|client| client.join().is_ok());
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(all_well);
}

#[test]
fn a_box_goes_back_to_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.qcow2").display().to_string();
    let run = |args: &[&str]| {
        let out = pocketbox(args)
            .env("POCKETBOX_DATA_DIR", dir.path().join("data"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    };
    let ok = |args: &[&str]| {
        let (ok, said) = run(args);
        assert!(ok, "{args:?}: {said}");
        said
    };
    let sh = |script: &str| ok(&[&file, "--no-work", "sh", "-c", script]);
    ok(&["new", &file, "--allow-host", "example.com"]);
    sh(
        "echo first > ~/note; dd if=/dev/urandom of=$HOME/big bs=1M count=20 2>&1; md5sum ~/big > ~/sum",
    );
    ok(&["snapshot", &file, "good"]);
    assert!(!run(&["snapshot", &file, "good"]).0);
    ok(&["set", &file, "--no-hosts"]);
    sh(
        "echo second > ~/note; echo x | dd of=$HOME/big seek=9 conv=notrunc 2>&1; sudo rm /usr/bin/env",
    );

    ok(&["restore", &file, "good"]);
    assert_eq!(
        sh("cat ~/note; md5sum -c ~/sum"),
        "first\n/home/user/big: OK\n"
    );
    // What was forbidden since then stays forbidden.
    assert!(!ok(&["set", &file]).contains("example.com"));
    ok(&["restore", &file, "before-restore"]);
    assert_eq!(
        sh("cat ~/note; ls /usr/bin/env 2>/dev/null; true"),
        "second\n"
    );

    ok(&["snapshot", &file, "before-restore", "--delete"]);
    let list = ok(&["snapshot", &file]);
    assert!(
        list.starts_with("good ") && list.lines().count() == 1,
        "{list}"
    );
    let (went, said) = run(&["restore", &file, "nothing"]);
    assert!(!went && said.contains("no snapshot"), "{said}");
    ok(&["snapshot", &file, "good", "--delete"]);
    assert_eq!(sh("cat ~/note"), "second\n");
}

/// As much of S3 as backups need: whole objects in memory, uploads in parts, copies of parts. It
/// lists one object at a time.
fn storage() -> String {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{Arc, Mutex};
    type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

    fn serve(stream: std::net::TcpStream, objects: &Objects) -> Option<()> {
        let mut input = BufReader::new(stream.try_clone().ok()?);
        let mut output = stream;
        loop {
            let mut line = String::new();
            input.read_line(&mut line).ok().filter(|n| *n > 0)?;
            let (method, address) = line.split_once(' ')?;
            let address = address.split(' ').next()?.to_string();
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                input.read_line(&mut line).ok()?;
                let Some((name, value)) = line.split_once(": ") else {
                    break;
                };
                headers.insert(name.to_lowercase(), value.trim().to_string());
            }
            let count = headers
                .get("content-length")
                .map_or(0, |n| n.parse().unwrap());
            let mut body = vec![0; count];
            input.read_exact(&mut body).ok()?;
            assert!(headers["authorization"].contains("Credential=test/"));

            let (path, query) = address.split_once('?').unwrap_or((&address, ""));
            let key = path.strip_prefix("/bucket/")?.to_string();
            let query: BTreeMap<_, _> =
                query.split('&').filter_map(|q| q.split_once('=')).collect();
            let range = |name: &str| {
                let (from, to) = headers.get(name)?.strip_prefix("bytes=")?.split_once('-')?;
                Some(from.parse::<usize>().ok()?..to.parse::<usize>().ok()? + 1)
            };
            let mut all = objects.lock().unwrap();
            let part = query.get("partNumber").map(|n| format!("up/{key}/{n:0>5}"));
            let answer = match (method, part) {
                ("GET", _) if query.contains_key("list-type") => {
                    let start = query["prefix"].replace("%2F", "/");
                    let skip = query.get("continuation-token");
                    let skip = skip.map_or(0, |n| n.parse::<usize>().unwrap());
                    let mut found = all.iter().filter(|(key, _)| key.starts_with(&start));
                    let item = |(key, data): (&String, &Vec<u8>)| {
                        let size = data.len();
                        format!(
                            "<Contents><Key>{key}</Key><ETag>&quot;e&quot;</ETag><Size>{size}</Size></Contents>"
                        )
                    };
                    let mut page = found.nth(skip).map(item).unwrap_or_default();
                    if found.next().is_some() {
                        let next = skip + 1;
                        page += &format!("<NextContinuationToken>{next}</NextContinuationToken>");
                    }
                    page.into_bytes()
                }
                ("POST", _) if query.contains_key("uploads") => b"<UploadId>1</UploadId>".into(),
                ("PUT", Some(part)) => {
                    let data = match headers.get("x-amz-copy-source") {
                        Some(from) => {
                            let from = &all[from.strip_prefix("bucket/")?];
                            from[range("x-amz-copy-source-range")?].to_vec()
                        }
                        None => body,
                    };
                    all.insert(part, data);
                    b"<ETag>&quot;p&quot;</ETag>".into()
                }
                ("POST", _) => {
                    let start = format!("up/{key}/");
                    let parts: Vec<_> = all.extract_if(.., |k, _| k.starts_with(&start)).collect();
                    all.insert(key, parts.into_iter().flat_map(|(_, data)| data).collect());
                    b"<ETag>&quot;e&quot;</ETag>".into()
                }
                ("GET", _) => all[&key][range("range")?].to_vec(),
                ("DELETE", _) => all.remove(&key).map(|_| Vec::new())?,
                _ => Vec::new(),
            };
            drop(all);
            let size = answer.len();
            write!(
                output,
                "HTTP/1.1 200 OK\r\nETag: \"p\"\r\nContent-Length: {size}\r\n\r\n"
            )
            .ok()?;
            output.write_all(&answer).ok()?;
        }
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let objects = Objects::default();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let objects = objects.clone();
            std::thread::spawn(move || serve(stream, &objects));
        }
    });
    format!("http://{address}")
}

#[test]
fn a_box_comes_back_from_a_backup() {
    comes_back_from(&storage());
}

/// The same with a storage by others, which `scripts/test-s3.sh` starts.
#[test]
#[ignore = "needs a storage: scripts/test-s3.sh"]
fn a_box_comes_back_from_real_storage() {
    let storage = std::env::var("POCKETBOX_TEST_S3").expect("the address of a storage");
    comes_back_from(&storage);

    let dir = tempfile::tempdir().unwrap();
    let run = |id: &str, secret: &str, args: &[&str]| {
        let out = with_storage(pocketbox(args), &storage, dir.path())
            .env("AWS_ACCESS_KEY_ID", id)
            .env("AWS_SECRET_ACCESS_KEY", secret)
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    };
    let odd = "s3://bucket/a b/\u{3131}";
    for args in [
        &["new", "a+1.qcow2"][..],
        &["backup", "a+1.qcow2", odd],
        &["fetch", &format!("{odd}/a+1"), "b.qcow2"],
    ] {
        let (ok, said) = run("test", "test-secret", args);
        assert!(ok, "{args:?}: {said}");
    }
    let read = |name| std::fs::read(dir.path().join(name)).unwrap();
    assert!(read("a+1.qcow2") == read("b.qcow2"));

    for (id, secret, place, why) in [
        ("test", "wrong", "s3://bucket/x", "SignatureDoesNotMatch"),
        ("wrong", "wrong", "s3://bucket/x", "InvalidAccessKeyId"),
        ("test", "test-secret", "s3://missing/x", "NoSuchBucket"),
    ] {
        let (ok, said) = run(id, secret, &["backup", "a+1.qcow2", place]);
        assert!(!ok && said.contains(why), "{said}");
    }
}

/// The command in `dir` with this storage, and with nothing of the user's own keys.
fn with_storage(mut command: Command, storage: &str, dir: &std::path::Path) -> Command {
    command
        .current_dir(dir)
        .env("POCKETBOX_DATA_DIR", dir.join("data"))
        .env("AWS_ENDPOINT_URL", storage)
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test-secret")
        .env("AWS_CONFIG_FILE", dir.join("none"))
        .env("AWS_SHARED_CREDENTIALS_FILE", dir.join("none"))
        .stdin(std::process::Stdio::null());
    for name in [
        "AWS_ENDPOINT_URL_S3",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_SESSION_TOKEN",
    ] {
        command.env_remove(name);
    }
    command
}

fn comes_back_from(storage: &str) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("disk");
    std::fs::create_dir(&folder).unwrap();
    let run = |args: &[&str]| {
        let out = with_storage(pocketbox(args), storage, dir.path())
            .output()
            .unwrap();
        let text = |b: Vec<u8>| String::from_utf8_lossy(&b).trim().to_string();
        (out.status.success(), text(out.stdout), text(out.stderr))
    };
    let ok = |args: &[&str]| {
        let (ok, out, err) = run(args);
        assert!(ok, "{args:?}: {out} {err}");
        (out, err)
    };
    let sh = |file: &str, script: &str| ok(&[file, "--no-work", "sh", "-c", script]).0;
    ok(&["new", "tools.qcow2"]);
    sh(
        "tools.qcow2",
        "dd if=/dev/urandom of=$HOME/big bs=1M count=40; md5sum ~/big > ~/sum",
    );

    for place in ["s3://bucket/boxes", &folder.display().to_string()] {
        let of_box = format!("{place}/tools");
        sh("tools.qcow2", "echo first > ~/note");
        let (first, _) = ok(&["backup", "tools.qcow2", place]);
        sh("tools.qcow2", "echo second > ~/note");
        let (_, said) = ok(&["backup", "tools.qcow2", place]);
        if place.starts_with("s3:") {
            let sent = said.split(' ').nth(2).and_then(|mb| mb.parse::<u32>().ok());
            assert!(sent.unwrap() < 40, "{said}");
        }
        assert_eq!(ok(&["backup", &of_box]).0.lines().count(), 2);

        let files = [dir.path().join("new.qcow2"), dir.path().join("old.qcow2")];
        ok(&["fetch", &of_box, "new.qcow2"]);
        ok(&["fetch", &first, "old.qcow2"]);
        let look = "cat ~/note; md5sum -c ~/sum";
        assert_eq!(sh("new.qcow2", look), "second\n/home/user/big: OK");
        assert_eq!(sh("old.qcow2", look), "first\n/home/user/big: OK");
        assert!(
            !run(&["fetch", &of_box, "new.qcow2"]).0,
            "it is there already"
        );
        for file in files {
            std::fs::remove_file(file).unwrap();
        }

        ok(&["backup", "tools.qcow2", place, "--keep", "1"]);
        assert_eq!(ok(&["backup", &of_box]).0.lines().count(), 1);
    }
    let (went, _, said) = run(&["backup", "tools.qcow2", "missing"]);
    assert!(!went && said.contains("not a folder"), "{said}");
}

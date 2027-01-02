# pocketbox

pocketbox runs Linux in a single process on the host. The aim is to run it anywhere and to take it along with the work in progress.

[First run](docs/guide/README.md) · [All guides](docs/README.md) · [Rust, Go and Python](docs/api/README.md) · [TypeScript in a browser](docs/api/browser.md) · [Dockerfile](docs/guide/docker.md) · [Upgrade](docs/migration/v0.0.1.md)

The executable has a Linux kernel and Alpine Linux inside. It needs no Docker, no installation, no administrator rights and no network. A hypervisor is optional. The Linux build runs directly on a server or in a container without access to `/dev/kvm`.

```sh
pocketbox exec -- uname -a
pocketbox exec -m ./project:/work -w /work -- sh -c 'ls -la'
pocketbox exec --allow-host api.example.com -- wget -qO- https://api.example.com/
pocketbox shell
```

By default, `exec` shares no host folders and allows no outbound hosts. Opening a box can share the current directory read-write at `/work`. Use `--no-work` to keep it private.

![Pocketbox Runtime runs a Linux program in one process. The CPU engine runs instructions on the host CPU. The Linux kernel and virtual devices handle file and network I/O through the host system on macOS, Windows or Linux.](docs/assets/architecture.svg)

The CPU engine uses hardware acceleration when available and falls back to JIT compilation. It runs the program’s ARM64 instructions. The Linux kernel handles system calls and is the only part built as WebAssembly and compiled to machine code ahead of time.

Green is our own work, as are the boxes, their backups and the making of executables below. The kernel is from [unkernel](https://github.com/pithings/unkernel), and the virtual machine around it with its devices from [unkernel-rs](https://github.com/NJannasch/unkernel-rs), with [changes](THIRD-PARTY.md).

## Download

A [release](https://github.com/loykin/pocketbox/releases) has one file for each system: `pocketbox-windows-x64.exe`, `pocketbox-linux-x64` (glibc 2.35 or newer) and `pocketbox-macos-arm64`. On macOS and Linux:

```sh
file=pocketbox-macos-arm64      # or pocketbox-linux-x64
url=https://github.com/loykin/pocketbox/releases/latest/download
curl -fL -O "$url/$file" -O "$url/SHA256SUMS"
shasum -a 256 --ignore-missing -c SHA256SUMS      # on Linux: sha256sum --ignore-missing -c SHA256SUMS
chmod +x "$file"
./"$file" exec -- uname -a
```

In PowerShell on Windows, where the two hashes have to be the same:

```powershell
$url = "https://github.com/loykin/pocketbox/releases/latest/download"
curl.exe -fL -O "$url/pocketbox-windows-x64.exe" -O "$url/SHA256SUMS"
(Get-FileHash pocketbox-windows-x64.exe).Hash
Select-String windows SHA256SUMS
.\pocketbox-windows-x64.exe exec -- uname -a
```

- The hash shows that the file arrived as it is in the release, not who made it.
- The files are not signed with a certificate. macOS refuses to start one that a browser downloaded until `xattr -d com.apple.quarantine pocketbox-macos-arm64`; with `curl` that is not needed. Windows may warn before the first start.
- `pocketbox-notices.txt` has the licences of everything inside, `pocketbox-sources.tar` the source of the kernel and of Alpine's packages. `pocketbox licenses` prints the same notices and where the source is.

## Boxes

A box is a Linux with everything that was done in it, in one file:

```sh
pocketbox new tools.qcow2 --allow-host alpinelinux.org
pocketbox tools.qcow2                        # a shell in it, with the current folder at /work
pocketbox tools.qcow2 sudo apk add git make
pocketbox tools.qcow2 make test              # a command in it, on the current folder
pocketbox snapshot tools.qcow2 good          # keep it as it is now, in the same file
pocketbox restore tools.qcow2 good           # back to that
cp tools.qcow2 backup.qcow2                  # when it is not running
```

- What is installed or changed in it stays. `/work` is the folder of the host, not in the box. `/tmp` is empty at every start.
- To move it, copy the file: the Linux inside is the same on every system, only pocketbox itself is not. A copy has all of it, **logins too**, so keep it as you would keep those.
- A snapshot takes no time and only the space of what changes after it. `pocketbox snapshot tools.qcow2` lists them, `--delete` after the name deletes one. `restore` keeps what the box was until then as `before-restore`, so it can be undone, and leaves hosts, ports and the other settings as they are now. The files in `/work` are not in the box and stay. Both need the box not to be running. A copy of the file has the snapshots too, with whatever was deleted since: a login, for example. Space that gets free is used again, but the file does not always get smaller.
- A backup is the box itself, with the time in its name, in a folder or in S3:

  ```sh
  pocketbox backup tools.qcow2 s3://bucket/boxes     # or a folder, on another disk for example
  pocketbox backup s3://bucket/boxes/tools           # lists the backups of it
  pocketbox fetch s3://bucket/boxes/tools            # gets the newest, on any computer
  pocketbox open --trust tools.qcow2 ./server        # starts it there without asking
  ```

  To S3 goes only what changed since the last backup from the same computer, if the storage can copy the rest itself. `--keep 7` deletes the older ones of this box there. The box must not be running meanwhile. Keys and region are those of the AWS tools (`AWS_ACCESS_KEY_ID` and so on, `~/.aws`, or the role of an EC2 machine or container; not a login with SSO by itself), and `AWS_ENDPOINT_URL` is for other storage with the same interface. Nothing is encrypted by pocketbox: whoever can read the bucket can read the box, logins too, so keep it private and let the storage encrypt. An upload that was killed leaves parts behind that cost money: a lifecycle rule of the bucket can delete them.
- Different boxes run at the same time. A command for one that runs already goes into it, beside the others: to look at the logs of a server, for example. It gets the memory, network and `/work` the box was started with. The box runs until the last command in it has ended.
- `pocketbox status tools.qcow2` says whether it runs, since when and with what. `pocketbox stop tools.qcow2` asks the commands in it to end (`SIGTERM`), ends them by force after 8 seconds or those of `--timeout`, and returns when the file is complete.
- A box can stop in the middle of its work and go on later, here or on another computer:

  ```sh
  pocketbox pause tools.qcow2                        # programs, memory and all go into the file
  scp tools.qcow2 other:                             # with the folder it had at /work, if it needs that
  pocketbox resume tools.qcow2 -w project            # there; everything goes on where it was
  ```

  What goes along is the command the box was started with, and all it has started; commands that were sent into the box later end. `/work` is not in the file: a file the box had open there goes on if the folder given with `resume` has it, and is gone for it if not. Connections to other computers break, as with a cable that was pulled for long, and servers in the box take new ones again. The command that was running here ends with status 147, and what it had written until then is out. A program for a terminal needs one to go on.

  The other computer needs a pocketbox with the same kernel. If there is none, `pocketbox open --anew tools.qcow2` starts the box from its disk, without what it was doing. The file grows by the memory in use, compressed, and has in it whatever was there, **keys given with `-e` too**. Snapshots and backups of a paused box have the memory as well, so they can go on, too; once a box goes on, the memory is gone from it. Two copies of one paused box both go on, and do the same things twice.
- `-e NAME=VALUE` gives a command a variable, `-e NAME` the one of that name here, so that a key is not in the list of processes, and `--env-file FILE` those in a file. They are not kept in the box, unless a program in it writes them down or the box is paused.
- It has no network but for the hosts it was given, with `new`, for good with `pocketbox set tools.qcow2 --allow-host NAME`, or for one run with `pocketbox tools.qcow2 --allow-host NAME …`. Options go before the command. On another computer a box has to be allowed its hosts again: it asks, or start it with `pocketbox open --trust tools.qcow2`.
- It can be a server: after `pocketbox set web.qcow2 -p 8080:80`, port 8080 of this computer leads to port 80 in the box while `pocketbox web.qcow2 ./server` runs. Only this computer gets there; with `-p 0.0.0.0:8080:80` others do too. TCP over IPv4 only, up to 256 connections at once, and one with nothing said for two minutes is closed. Another computer has to allow the ports as it has to allow the hosts.
- `-w DIR` gives it another folder, `--read-only` lets it only read, `--no-work` gives none. The home directory as a whole is not given unless named.
- `-i` hands on what is piped in.
- An executable with tools makes boxes that have them: `./devbox --pocketbox new tools.qcow2`.
- For services and schedulers: on `SIGTERM`, as systemd, Docker and Kubernetes send it, the commands in the box are asked to end as with `stop`; give it 15 seconds. The exit status is that of the command, 128 and the number of the signal that ended it, 127 if there is none of that name, 126 if it cannot be run, and 125 if pocketbox itself had an error. A command of your own that ends with 125 looks the same from outside, so where that has to be told apart, read `--json`: an object with `exit_code` in it means the command ran, and nothing on standard output means pocketbox never got that far. `status`, `snapshot`, `backup` have `--json`, and `set` prints it anyway.
- If it is killed, what the guest had synced is there at the next start.
- The file is qcow2 with a GUID partition table: `qemu-img` can check and convert it, and the data is an ext4 file system. The kernel is in pocketbox, so other programs cannot boot it. Files that are compressed, encrypted, based on others or have snapshots with memory of other programs are refused. A pocketbox opens the boxes of older ones; an older one says so if it cannot open a newer box.

## Making an executable

Try the [offline log checker](docs/guide/pack.md) or [build from a Dockerfile](docs/guide/docker.md).

pocketbox itself has a plain Linux and no tools. What goes on top is up to you: `pocketbox pack` makes an executable like itself with that inside, from a recipe. Neither making nor running it needs anything else.

For a project that needs Git, Make and Python, you can put all three in one file:

```sh
pocketbox pack -o tools --allow-host alpinelinux.org --run 'apk add git make python3'
./tools exec -m .:/work -w /work -- make test
```

For CI, copy the Linux x64 build of `tools` into the image you already use, with `COPY tools /usr/local/bin/tools` in the Dockerfile. Run `tools exec -m .:/work -w /work -- make test` in the checkout.

Here is a `pocketbox.toml` that puts a coding agent in the executable along with its tools:

```toml
output = "devbox"
run = ["apk add git python3"]                # as root in the guest
add = ["./agent:/usr/local/bin/agent"]       # files of the host, put in after that

[build]                                      # the guest that runs the commands
mem = 1024
allow-hosts = ["alpinelinux.org"]

[start]                                      # how the executable starts
command = ["agent"]
terminal = true                              # a program for the terminal
mem = 1024
allow-hosts = ["api.example.com"]
work = "/work"                               # where the current directory is in the guest
state = "devbox.state"                       # keeps changes, in a file beside the executable
private = ["/home/user/.agent"]              # kept for this user on this computer: logins
```

```sh
pocketbox pack                  # or: pocketbox pack -f other.toml
./devbox "fix the tests"
```

[examples/](examples/README.md) has recipes for a Python program, two coding agents that log in with a subscription, a chat page on top of one, and x86-64 programs.

- Without build mounts, the result of `run` is kept in the cache and used again until they or the base change, so another agent or setting takes seconds and no downloads. `--refresh` runs them again, for newer packages.
- `from = "tools"` starts from another packed executable: make one with the tools, and several on top of it.
- Kept is what the commands change outside `/data`, `/dev`, `/mnt`, `/proc`, `/run`, `/sys` and `/tmp`. Added files belong to the owner of the directory they go to.
- The state file has all changes to the guest's files. Moving it with the executable moves the work along. One run at a time can use it; another one ends with an error, held apart by the `.lock` file beside it.
- **Do not pack credentials**: whoever has the executable can read them. Log in inside instead, and name the folder where the program keeps that in `private`; otherwise the state file has it.
- `private` folders are neither in the executable nor in the state file, so both can be given to others, who then log in themselves. They are on a disk file in `~/Library/Application Support/pocketbox/private` on macOS, `~/.local/share/pocketbox/private` on Linux and `%LOCALAPPDATA%\pocketbox\private` on Windows, or in `$POCKETBOX_DATA_DIR/private`. It belongs to the executable at that path: moved, it starts with new ones. They start with what the executable or the state file has there, and what a state file had before a folder became private stays in it. They too are for one run at a time.
- Without `[start]` the executable is a pocketbox to give a command to, and `devbox --pocketbox shell` makes it that. Other options of `exec` and `shell` go into `start.options`; a program without a terminal can have `start.env` and `start.timeout`.
- `--into FILE` puts the result into the pocketbox executable of another system instead of the running one, see [below](#for-other-systems).
- Everything can be given on the command line too, see `pocketbox pack --help`. Git Bash on Windows changes guest paths there into Windows paths unless `MSYS_NO_PATHCONV=1` is set; a recipe is not affected.

### Step by step

With `steps` a recipe copies files and runs commands in the order written, and keeps the result of each:

```toml
#:schema https://raw.githubusercontent.com/loykin/pocketbox/main/crates/pocketbox-cli/src/pack/schema.json
output = "myapp"
workdir = "/app"                             # where steps run and the executable starts
env = { PYTHONUNBUFFERED = "1" }             # for the steps and later

steps = [                                    # in this order
  { run = "apk add python3" },
  { copy = "src", to = "src", exclude = ["__pycache__"] },   # from the folder of the recipe
]

[build]
allow-hosts = ["alpinelinux.org"]

[start]
command = ["python3", "src/main.py"]
```

- With build mounts, commands run every time. Without them, a change of `src` here copies that again and installs nothing. A command runs again if it, a step before it or what it starts from changes; `--refresh` does all again.
- Steps are run by root with `/bin/sh -c`, with 1024 MiB if `build.mem` says nothing else.
- What is copied belongs to root. The contents of a folder go into `to`; a file goes into it if it ends with `/` or is a folder already. `exclude` has exact paths in the folder, no patterns; what `pack` makes itself is never copied.
- `run` and `add` stay for what is simple: `run` is one step for all, and cannot be together with `steps`. `add` comes last, and its files belong to the owner of the folder they go to.
- `#:schema` lets editors complete and check the file. `pocketbox pack --schema > pocketbox.schema.json` has the same for the version you use. The recipe can also be `pocketbox.json`, with the same names and `"$schema"`.

### From a container image

Where Alpine does not have what you need, such as glibc or a certain version, a recipe can start from the files of a container image. pocketbox fetches them itself; Docker is not needed, neither to make the executable nor to run it.

```toml
from = "python:3.13-slim"                    # Debian with Python 3.13; always with its tag
```

- The image has to be there for linux/arm64, as most are, and have a `/bin/sh`. Only images anyone can download without a login are fetched, and layers compressed with zstd are not supported. `--refresh` asks for the image anew.
- `from = "image.tar"` takes one of your own, from `docker save`; build it with `--platform linux/arm64`.
- What the image says of variables, folder, user and command counts unless the recipe says something else: `env`, `workdir`, `user` and `start.command`. An image that names no user is run by root. Boxes made with the executable keep the first three. Its volumes, ports and health checks mean nothing here.

### For other systems

The Linux inside is the same everywhere, so one machine can make the executables for all: get those of the other systems from the same release and name them with `--into`.

```sh
pocketbox pack                                                      # for this system
pocketbox pack --into pocketbox-windows-x64.exe -o devbox.exe
pocketbox pack --into pocketbox-linux-x64 -o devbox-linux
```

- Without build mounts, these builds can reuse cached command results across host targets.
- One for macOS has to be made on macOS, which signs it. From there all three can be made.
- One for Linux that was made on Windows needs `chmod +x` where it is used.
- Whoever passes the results on passes on the kernel and Alpine inside too: see [Licence](#licence).

## Status

| Host | State |
|---|---|
| macOS on Apple silicon | Works. Uses Hypervisor.framework, or the JIT where that is not available |
| Linux on x64 | Works, also tried on a server. Uses the JIT, which needs AVX2 (most PCs since 2015); without it the slower one of the library runs |
| Windows on x64 | Works in the CI, not yet tried on other machines. Uses the JIT as on Linux |
| Linux and Windows on arm64 | Not tested, and only the slower JIT of the library |

The Linux inside is arm64 on every host, so that a box is the same everywhere: programs for it have to be built for arm64 Linux, or be packages of Alpine, which has them. On x64 hosts they are translated, which is slower than the hypervisor of a Mac. Programs for x86-64 Linux run too, more slowly: see [examples/](examples/README.md#programs-for-x86-64).

The isolation has had a review by the project itself, and none by anyone else: [docs/isolation.md](docs/isolation.md) says what it covers and what it does not.

## In a Rust program

The library runs the same Linux inside your program, for tests that need a server or for code that is to stay apart. It is not on crates.io yet. In `Cargo.toml`, add the Git dependency below. To pin a build, add `rev` with the commit you tested.

```toml
[dependencies]
pocketbox = { git = "https://github.com/loykin/pocketbox" }

# The kernel is wasm that runs in your program, far too slow in a debug build without this.
[profile.dev.package."*"]
opt-level = 3
```

```rust
use pocketbox::Machine;
use std::time::Duration;

let valkey = Machine::open("valkey.qcow2").temporary().publish(6379).start()?;
let server = valkey.command(["valkey-server", "--protected-mode", "no"]).spawn()?;
valkey.wait_for_port(6379, Duration::from_secs(20))?;
let address = ("127.0.0.1", valkey.port(6379)?);
let there = valkey.run(["valkey-cli", "DBSIZE"])?.success()?.text();
```

- `Machine::open` starts a box and keeps what changes in it. With `temporary` that is forgotten, and many can start from the same file at the same time. `Machine::plain` needs no file.
- `publish` finds a free port of this computer, which `port` tells. A machine reaches only the hosts of its box and those named with `allow_host`.
- A name that is not allowed does not exist for the programs in it, and an address refuses them, both at once.
- With `open_input` a command that was started gets input with `write` while it runs, until `close_input`.
- It stops with `stop`, or when it is dropped.
- `Machine::open(file).create(size)` makes the box. While a machine runs, `snapshot` and `backup` keep what is on its disk.
- `pause` keeps the box with its memory and the commands that run in it. `Machine::open(file).resume().start()` goes on from there, also on another computer. With `temporary` too, many machines start from the same moment, with their servers already up.
- `pocketbox::boxes` has the rest of what the command does with the files of boxes, such as `restore` and `fetch`. The `kind` of an error says whether a box is in use, for one.
- The build puts the Linux into your program, which then needs no network and no files where it runs. It is not in this repository: the first build downloads it, about 20 MB, checks it against digests in the library and keeps it in the cache of the user (`POCKETBOX_CACHE_DIR`).
- The first start on a computer compiles the kernel, which takes seconds on a fast one and up to a minute on a slow one, and keeps it in that cache. `on_kernel_compile` tells your program before. To put the compiled kernel in too, have `pocketbox embed-files guest` of the same version write a folder, and name it in `POCKETBOX_EMBED` for your build, with its full path.
- A build without a network needs that folder as well, or a cache that a build before has filled. `cargo build --offline` is only about crates: it does not keep the build script of this library from downloading the Linux.
- Whoever passes such a program on has to provide the source of the parts under the GPL, see [Licence](#licence). `pocketbox::GUEST` names the release that has it.
- On macOS the program needs the entitlement in `scripts/pocketbox.entitlements` to use the hypervisor; without it the JIT runs the guest.
- The interface may still change.

[examples/testing](examples/README.md#a-database-for-every-test) is a project with such tests.

## In Go, Python, C and others

The [Go module](pocketbox.go) and [Python package](sdk/python/pocketbox/__init__.py) embed Linux in the calling process through the C library. Go needs no C compiler for it: `go get` also gets the library, and `go build` makes one file with all of it. See [SDK installation and examples](docs/api/README.md). To build and test both packages from source, run these commands from the repository root.

```sh
scripts/core.sh
python3 scripts/sdk.py --cli target/dist/pocketbox
```

The [Core build](docs/sdk-distribution.md#one-tested-core-per-release) produces the CLI, native libraries and a manifest. The second command checks the installed packages against that build and writes the Core ZIP and the Python wheel to `target/dist/sdk`. Both contain the guest, as does the [Go module with the libraries](docs/sdk-distribution.md#the-go-modules). See [pocketbox.h](crates/pocketbox-c/include/pocketbox.h) for the C API. The [Go example](examples/go/cmd/uppercase/main.go) imports `github.com/loykin/pocketbox`. For an existing box, the same API supports running a temporary copy.

```go
machine, err := pocketbox.Start(pocketbox.Options{File: "valkey.qcow2", Temporary: true, Publish: []uint16{6379}})
out, err := machine.Run(ctx, "valkey-server", "--version")
```

Go also supports snapshots, backups, pause and resume. Python supports synchronous commands, persistent and temporary boxes, shared folders and published ports.

What the Rust section says of the entitlement on macOS and of the GPL holds here too.

## Building

The build scripts use Rust, a C linker and Python 3.9 or newer. The [SDK checks](docs/api/README.md#build-the-sdks) also need Go, pip and venv, and a C compiler.

```sh
scripts/pack.sh      # target/dist/pocketbox
POCKETBOX_CACHE_DIR="$PWD/target/guest" UNKERNEL_RS_CACHE_DIR="$PWD/target/guest" cargo test --release --workspace
scripts/check.sh     # everything to check before a push
```

The first build downloads the Linux that goes into it: the kernel, and an Alpine image. [guest.json](guest.json) names their release and has their SHA-256 digests, which every build checks. `scripts/kernel.sh --build` makes the same kernel from source with a Linux Docker engine instead, which also happens where no release has it yet. The executable runs on its own as before. On macOS, `SIGN` names the identity to sign with.

Pushing a tag matching `v` and the workspace version in `Cargo.toml` runs the [release workflow](.github/workflows/release.yml). It tests each host's CLI, Core and SDK packages and checks the three sets before drafting a GitHub release with checksums, sources and notices. Manual runs produce artifacts only. Once the draft is published, [another workflow](.github/workflows/go-module.yml) makes the libraries available to `go get`. Publication to package registries is separate.

The Linux has [releases of its own](.github/workflows/guest-release.yml), made by the tag that [guest.json](guest.json) names, and only when it changes. They stay as they are, for the builds of older versions. `pocketbox --version` tells which one an executable has, and which build of the library.

## Layout

- `src/`: the library, with the guest that goes into programs
- `crates/pocketbox-cli/`: the command `pocketbox`, with `pack`
- `crates/pocketbox-c/`: the library for C, over that of Rust
- `crates/pocketbox-cpu/`: the engine that runs guest code fast, with JITs for arm64 and x86-64 and a hypervisor backend
- `crates/pocketbox-host/`: what it needs of the system it runs on, the same on all of them
- `scripts/release/`: the sources and notices that go with a release
- `third_party/unkernel-rs/`: the VM host library, see [THIRD-PARTY.md](THIRD-PARTY.md)

Environment variables: `POCKETBOX_HV=0` turns the hypervisor off, `POCKETBOX_JIT=0` the JIT, `POCKETBOX_STATS=1` prints counters, `POCKETBOX_CACHE_DIR` moves the download cache.

## Licence

[MIT](LICENSE). What comes from others keeps its own licence, see [THIRD-PARTY.md](THIRD-PARTY.md). The executable has a Linux kernel inside, which is GPL-2.0-only, and Alpine packages under the GPL: whoever passes it on, or one made with `pack`, has to provide their source too. For what a release has inside that is its `pocketbox-sources.tar`, to be passed on along with `pocketbox-notices.txt`; packages that a recipe adds are not in there. `pocketbox licenses` tells whoever has only the executable, `devbox --pocketbox licenses` if it has a `[start]`. An executable you built yourself has only a short list there, unless `POCKETBOX_NOTICES` named the text of `scripts/release/notices.py` when it was built.

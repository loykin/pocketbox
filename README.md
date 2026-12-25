# pocketbox

A Linux work environment for agents in one executable. The aim is to run it anywhere and to take it along with the work in progress.

The executable has a Linux kernel and Alpine Linux inside. It needs no Docker, no installation, no administrator rights and no network.

```sh
pocketbox exec -- uname -a
pocketbox exec -m ./project:/work -w /work -- sh -c 'ls -la'
pocketbox exec --allow-host api.example.com -- wget -qO- https://api.example.com/
pocketbox shell
```

The guest reaches only the folders mounted for it and the hosts allowed to it; by default that is none.

## Making your own

pocketbox itself has a plain Linux and no tools. What goes on top is up to you: `pocketbox pack` makes an executable like itself with that inside, from a recipe. Neither making nor running it needs anything else.

`pocketbox.toml`:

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
```

```sh
pocketbox pack                  # or: pocketbox pack -f other.toml
./devbox "fix the tests"
```

- What the commands led to is kept in the cache and used again until they or the base change, so another agent or setting takes seconds and no downloads. `--refresh` runs them again, for newer packages.
- `from = "tools"` starts from another packed executable: make one with the tools, and several on top of it.
- Kept is what the commands change outside `/data`, `/dev`, `/mnt`, `/proc`, `/run`, `/sys` and `/tmp`. Added files belong to the owner of the directory they go to.
- The state file has all changes to the guest's files. Moving it with the executable moves the work along.
- **Do not pack credentials**: whoever has the executable can read them. The state file has those entered later.
- Without `[start]` the executable is a pocketbox to give a command to, and `devbox --pocketbox shell` makes it that. Other options of `exec` and `shell` go into `start.options`; a program without a terminal can have `start.env` and `start.timeout`.
- `--into FILE` uses the pocketbox executable of another system instead of the running one, except that one for macOS has to be made on macOS, which signs it.
- Everything can be given on the command line too, see `pocketbox pack --help`. Git Bash on Windows changes guest paths there into Windows paths unless `MSYS_NO_PATHCONV=1` is set; a recipe is not affected.

## Status

| Host | State |
|---|---|
| macOS on Apple silicon | Works. Uses Hypervisor.framework, or the JIT where that is not available |
| Windows and Linux on x64 | Works in the CI, not yet tried on other machines. Uses the JIT, which needs AVX2 (most PCs since 2015); without it the slower one of the library runs |
| Linux and Windows on arm64 | Not tested, and only the slower JIT of the library |

The isolation has had a review by the project itself, and none by anyone else: [docs/isolation.md](docs/isolation.md) says what it covers and what it does not.

## Building

```sh
scripts/pack.sh      # target/dist/pocketbox
cargo test --release --workspace
```

The first build downloads the kernel and the image and checks them against pinned SHA-256 digests. On macOS, `SIGN` names the identity to sign with.

## Layout

- `src/`: the `pocketbox` command, the guest that goes into the executable, and `pack`
- `crates/pocketbox-cpu/`: the engine that runs guest code fast, with JITs for arm64 and x86-64 and a hypervisor backend
- `third_party/unkernel-rs/`: the VM host library, see [THIRD-PARTY.md](THIRD-PARTY.md)

Environment variables: `POCKETBOX_HV=0` turns the hypervisor off, `POCKETBOX_JIT=0` the JIT, `POCKETBOX_STATS=1` prints counters, `POCKETBOX_CACHE_DIR` moves the download cache.

## Licence

[MIT](LICENSE). What comes from others keeps its own licence, see [THIRD-PARTY.md](THIRD-PARTY.md). The executable has a Linux kernel inside, which is GPL-2.0-only: whoever passes the executable on has to offer the source of that kernel.

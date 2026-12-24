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

## Packing tools

`pocketbox pack` makes an executable like itself, with more in its Linux. Neither making nor running it needs anything else.

```sh
pocketbox pack -o devbox --mem 1024 \
  --allow-host alpinelinux.org --run 'apk add git python3' \
  --add ./agent:/usr/local/bin/agent \
  -- exec --disk '{dir}/devbox.state' -m .:/work -w /work -- agent

./devbox "fix the tests"
```

- `--run` commands run as root in the guest, and what they change outside `/data`, `/dev`, `/mnt`, `/proc`, `/run`, `/sys` and `/tmp` is kept. Then `--add` puts in files of the host, which belong to the owner of the directory they go to.
- The arguments after `--` are those the new executable starts with, before its user's. `{dir}` in them is the directory it is in. `devbox --pocketbox shell` leaves them out.
- With `--disk`, all changes to the guest's files are kept in that file, so moving both files moves the work along. **Do not pack credentials**: whoever has the executable can read them.
- A pack can be packed again. `--into FILE` uses the pocketbox executable of another system instead of the running one, except that one for macOS has to be made on macOS, which signs it.
- `shell -- agent` instead of `exec -- agent` connects a program to the terminal.

## Status

| Host | State |
|---|---|
| macOS on Apple silicon | Works. Uses Hypervisor.framework, or the JIT where that is not available |
| Windows and Linux on x64 | The JIT exists but has not been tried on a real machine |
| Linux and Windows on arm64 | No fast engine yet |

The isolation has not had a security review.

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

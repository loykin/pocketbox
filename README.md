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

- `src/`: the `pocketbox` command, and the guest that goes into the executable
- `crates/pocketbox-cpu/`: the engine that runs guest code fast, with JITs for arm64 and x86-64 and a hypervisor backend
- `third_party/unkernel-rs/`: the VM host library, see [THIRD-PARTY.md](THIRD-PARTY.md)

Environment variables: `POCKETBOX_HV=0` turns the hypervisor off, `POCKETBOX_JIT=0` the JIT, `POCKETBOX_STATS=1` prints counters, `POCKETBOX_CACHE_DIR` moves the download cache.

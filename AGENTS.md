# pocketbox

One executable with a Linux VM inside, as a work environment for agents. It must need no installation, service, administrator rights or network, and behave the same on every host.

[Documentation](docs/README.md) links to the task guides, API examples and migration notes. Keep those examples in sync with the CLI, bindings and guest version.

## Where things are

- `src/lib.rs`: the library, which never uses the terminal, waits for signals or ends the process; its interface is not settled. `machine.rs` is the short way to use it, with `input.rs` for what its commands read, `boxes/mod.rs` and `running.rs` are what the command needs too; nothing else is public. `error.rs`: inside are the errors of wasmtime, and `outside` turns them into ours, as no type of another library may be in the interface (but the traits of serde). It has the guest files the executable carries (`build.rs`, `embedded.rs`) and `places.rs`, where things are kept. `boxes/` is a Linux in one qcow2 file: `qcow2.rs` the format, `parts.rs` its partition table, `backup.rs` and `s3.rs` backups, `session.rs` a command in it, `control.rs` how others get at one that runs, `paused.rs` the memory of one that was paused, by the command with one connection or by a `Machine` with all of its commands, `running.rs` a box from its start to its end, `overlay.rs` changes that are forgotten.
- `crates/pocketbox-cli/`: the command. `args.rs` has its options and `main.rs` chooses what to do: `open.rs` runs a box and `boxes.rs` does the rest with them, `vm.rs` and the others are for a VM without one. `pack/` makes an executable with more in its Linux: `erofs.rs` writes the image, `chunks.rs` compresses it, `exe.rs` puts it behind the executable. `recipe.rs` is `pocketbox.toml` or `.json`, and `schema.json` has to say the same for editors. `image.rs` makes the Linux of a container image, `steps.rs` runs steps in a box in the cache, with a snapshot after each.
- `crates/pocketbox-c/` exposes `machine.rs` to C. The header and `lib.rs` have to agree. The root Go module (`pocketbox.go`, and `native.go`, which loads the library without cgo) and `sdk/python` use it. Build both against one [Core manifest](docs/sdk-distribution.md#one-tested-core-per-release). Bump the C ABI revision on incompatible changes and update both bindings together.
- `crates/pocketbox-cpu/`: our engine for the guest's user code. `lib.rs` is the contract with the kernel, `patch.rs` hooks one particular kernel build, `arm64.rs` and `x64.rs` translate, `hv.rs` is Hypervisor.framework.
- `crates/pocketbox-host/`: what we need of the system we run on. Only here is asked which system it is, which `scripts/check-host.sh` sees to (not in `pocketbox-cpu` and the VM library). Read `docs/host.md` before you add to it, or wherever two systems differ. Whether a box runs is known from the lock on its file alone, and no answer is never the same as nobody.
- `third_party/unkernel-rs/`: vendored, see `THIRD-PARTY.md`. Change it only for hooks that cannot be elsewhere, keep them small, and list them there. Its own command and tests stay as they are.

pocketbox stays plain: no tool or agent belongs in the product. Support what users need to make their own. `examples/` shows how with recipes for some; nothing depends on them, and what they download or make is never committed.

Never commit the kernel (GPL-2.0-only) or images. Hardware acceleration is optional: without it everything has to work on the JIT.

## The guest goes into the program

A program with the library, in any language, must not download anything where it runs. Builds may. `build.rs` fetches the pinned files and puts them in; with `POCKETBOX_EMBED` set but empty it leaves them out, which is for tests and for the program that writes the files of a release. Each step names the one before: the guest in `guest.json`, the library built with it in `core.json`, and the CLI, C, Go and Python packages that core. `pocketbox --version` and the functions for it in each language tell both.

## Build and verify

```bash
scripts/pack.sh                      # target/dist/pocketbox, self-contained
scripts/core.sh                      # combined CLI and libraries, target/dist/lib/core.json
python3 scripts/sdk.py --cli target/dist/pocketbox  # package and test Go -> Python -> Go
scripts/test-rust.sh                 # a project of its own with the library, run without a network
export POCKETBOX_CACHE_DIR="$PWD/target/guest" UNKERNEL_RS_CACHE_DIR="$PWD/target/guest" POCKETBOX_EMBED=
cargo test --release --workspace     # with the kernel there
cargo clippy --release --workspace --all-targets
scripts/check.sh                     # all of these and more, before a push
scripts/test-s3.sh WEED              # backups to a real S3 storage, the `weed` of SeaweedFS
```

`scripts/kernel.sh` gets the guest, which is the kernel and the Alpine image, into `target/guest`, once, from the release that `guest.json` names or from where its files were before, or builds the kernel with Docker (`--build`, or where no release has it yet); `core.sh` and `check.sh` run it. `guest.json` has the versions, digests and places, and scripts, workflows and `build.rs` read them from there. Another guest needs:

1. a new `release` in `guest.json` with the new digests, and the same in `cache.rs` of the VM library, which a test compares; for another kernel also new places in `patch.rs` (`cargo run -p pocketbox-cpu --example find` helps to find them), and for other sources `scripts/release/guest.txt`. Saved memory names its kernel, so `VERSION` in `paused.rs` is only for what we change in that;
2. all of it on a branch, with the CI started there by hand, as builds of `main` would not find files that are nowhere yet;
3. the workflow "Guest release" started by hand there, which makes and checks the files and publishes nothing;
4. the tag on that very commit, which publishes them, and then `main` moved to it without another commit.

The Go module with the libraries is made by `scripts/gomod.py` and never committed, see [the Go modules](docs/sdk-distribution.md#the-go-modules). `go.mod` names its version, which is that in `Cargo.toml`. Never ask the public Go proxy for a version that is not released.

A published guest never changes, and its tag is never moved: a mistake in it gets the next number.

The CI has no macOS, so run `scripts/check.sh` on a Mac. By hand, tests there use neither the hypervisor (only signed programs get it) nor, in the VM library, our engine, which it does not prefer on its own: `POCKETBOX_JIT=1` is what turns that on, and only that value does. The library's own JIT runs where ours does not.

The `jit` block of `--json` counts that one and not ours, so it reads the other way round: `enabled` is false while our engine runs, true with `POCKETBOX_JIT=0`, and `requested` only says the guest asked `kw_host_jit_caps` what the host offers. `POCKETBOX_STATS=1` is where ours reports its own counters.

Before work on the speed on x64, on x86-64 boxes, KVM or WHP, read `docs/x64-speed.md`: it has what was tried, with numbers, and why it is not in the product. Add to it what you try.

A translator change needs `tests.rs` of the engine: its results are compared with those recorded on an arm64 processor.

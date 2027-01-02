# Third-party code

## unkernel-rs (in this repository)

`third_party/unkernel-rs` is [unkernel-rs](https://github.com/NJannasch/unkernel-rs) v0.18.0, commit `29484d9237f3bfea6ebe07a315c52d612d09da4b`, Copyright (c) 2026 Nils Jannasch, MIT OR Apache-2.0 (its `LICENSE-MIT` and `LICENSE-APACHE`).

Changed there, in what is listed here only (compare with that commit), and without its `Cargo.lock`, `skills`, `llms.txt` and `pkgjail.yaml`, and what is for phones or its web site: `bindings/uniffi`, `examples/android-app`, `examples/android-kotlin`, `docs`, `book.toml`, `assets/demo.gif` and the workflows `pages.yml` and `uniffi-ci.yml`:

- `host.rs`, `monitor.rs`, `cache.rs`: calls to `pocketbox-cpu`
- `embedded.rs`, `cache.rs`, `host.rs`: a guest the program carries itself, with a kernel for any processor the engine runs on, or one that the first start compiles, also where nothing can be kept
- `disk.rs`, `embedded.rs`, `host.rs`: a root disk that is not a file
- `net.rs`: connections to published ports are taken at once instead of every 15 ms, asked for again soon when the guest had no room, and wait instead of being dropped when there are too many, and end an older connection the guest still has with the same port
- `net.rs`: a name that is not allowed does not exist, where it is refused there and musl goes on waiting
- `disk.rs`, `embedded.rs`, `host.rs`, `main.rs`: disks the program brings itself, for each VM its own, and what new disks are made from
- `disk.rs`, `host.rs`, `lib.rs`: a second writable disk, with a label of its own
- `kwtty.rs`, `host.rs`: command output as it arrives
- `kwtty.rs`, `vsock.rs`: retry a refused connection as soon as the guest signals that kwtty is listening
- `cache.rs`: use our SMP kernel, which a release of pocketbox has, and keep the release pins for distro images
- `cache.rs`, `embedded.rs`: tells the program before it compiles the kernel, and why
- `cache.rs`: no warning about a kernel without `atomic.fence`, as ours makes its barriers of an atomic store and load instead
- `host.rs`: accept the kernel's two IRQ_SYNC progress notifications
- `host.rs`: reuse finished fork workers within one VM through `pocketbox-cpu`, retaining the worker limit and sandbox
- `fs9p.rs`: no links that lead out of a shared folder by another link or by a move
- `host.rs`: the CPUs are gone before the memory
- `host.rs`: VMs that start at the same time load the kernel once
- `host.rs`, `lib.rs`: faults on macOS can be found with signals, so that programs signed by Apple can use the library for C
- `host.rs`: the library's JIT stays on beside our engine, for x86-64 programs
- `host.rs`: shutdown without waiting for the guest's init
- `host.rs`, `host/frozen.rs`, `vsock.rs`, `vsock/saved.rs`, `fs9p.rs`, `fs9p/saved.rs`, `limits.rs`, `lib.rs`: a guest stands still where its memory was taken, and goes on elsewhere with its connections and mounts
- `host.rs`: where there is no Landlock, the sandbox says so instead of naming a setting there is none of
- `fs9p.rs`, `fs9p/fids.rs`: a guest can hold as many files of a shared folder as it has room for, where it is 8192 there
- `oci.rs`: hands out an image's layers and config as they are, fetches anew on request, and says which processor or compression it cannot take
- `bindings/python/src/lib.rs`: the field for the second disk
- `tests/integration.rs`: the test of `vsock_listen` reads up to the guest's end before it closes, without which it failed at times
- `Cargo.toml`: the dependency, no profile, which belongs to the workspace, and a feature for its command, so that others do not build what only that needs

`crates/pocketbox-cli` of pocketbox began as its command line, used under its MIT licence.

## In the executable, not in this repository

A release has the licences of all of this in `pocketbox-notices.txt` and prints them with `pocketbox licenses`, and the source of the guest in `pocketbox-sources.tar`. A release of the guest, which `guest.json` names, has both too, for programs that are built with the library. `scripts/release/` makes them; its `guest.txt` lists the guest's parts with version, licence and place of the source, and [SOURCES.md](scripts/release/SOURCES.md) says how they belong together.

- The SMP kernel of [unkernel at 688b42a](https://github.com/pithings/unkernel/commit/688b42a077518df47f421e04b916966f31f05f9d) is Linux 7.4 with unkernel's patches, GPL-2.0-only, with its processor emulator, GPL-2.0-or-later. `crates/pocketbox-cpu/src/patch.rs` changes this kernel when the executable is built.
- The base initramfs, disk template and Alpine Linux 3.24.4 image come from unkernel 0.3.0-261130-3ef745b, commit `3ef745b6d1bbe3c0af1f96cb0ed5591bf7ea2d56`. We replace `kw/layer/usr/bin/kwbox` with the tools compiled from the same commit as the kernel (`scripts/kernel/kwbox.sh`), and add its files for x86-64 and i386 programs (`scripts/kernel/x86.sh`). The initramfs has BusyBox (GPL-2.0-only) and unkernel's init, tools and drivers (GPL-2.0-or-later). The image has 18 packages, among them BusyBox, apk-tools and scanelf under GPL-2.0-only, and files of unkernel, GPL-2.0-or-later.
- The Rust crates in `Cargo.lock` that the system needs, all usable under permissive licences (`scripts/release/notices.py` refuses others), and Rust's standard library.

Programs in Go that use `github.com/loykin/pocketbox` also have [purego](https://github.com/ebitengine/purego) in them, Apache-2.0. The Go command gets it; it is not in anything that we publish.

Whoever passes the executable on has to provide the corresponding source of the parts under the GPL.

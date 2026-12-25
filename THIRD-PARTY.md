# Third-party code

## unkernel-rs (in this repository)

`third_party/unkernel-rs` is [unkernel-rs](https://github.com/NJannasch/unkernel-rs) v0.15.0, commit `2fdcc590e7ec3f4ac746c2a00c7296f3d6ece9e9`, Copyright (c) 2026 Nils Jannasch, MIT OR Apache-2.0 (its `LICENSE-MIT` and `LICENSE-APACHE`).

Changed there, in `src/` and `Cargo.toml` only (compare with that commit), and without its `Cargo.lock`:

- `host.rs`, `monitor.rs`, `cache.rs`: calls to `pocketbox-cpu`
- `embedded.rs`, `cache.rs`, `host.rs`: a guest the program carries itself, with a kernel for any processor the engine runs on
- `disk.rs`, `embedded.rs`, `host.rs`: a root disk that is not a file
- `kwtty.rs`, `host.rs`: command output as it arrives
- `fs9p.rs`: no links that lead out of a shared folder by another link or by a move
- `host.rs`: the CPUs are gone before the memory
- `host.rs`: shutdown without waiting for the guest's init
- `Cargo.toml`: the dependency, and no profile, which belongs to the workspace

`src/main.rs` of pocketbox began as its command line, used under its MIT licence.

## In the executable, not in this repository

- The Linux kernel of [unkernel](https://github.com/pithings/unkernel) 0.3.0-261130-3ef745b, GPL-2.0-only. Whoever passes the executable on has to offer the corresponding source.
- The Alpine Linux image of the same release; its packages have their own licences.
- The Rust crates in `Cargo.lock`.

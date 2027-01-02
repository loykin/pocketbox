# Core builds and SDK distribution

The [installation guide](api/README.md) covers the Core archive, the Go module and the Python wheel. Neither the Go module nor a Python package is published yet.

The goal is for a developer to install by name and then run the first guest with an empty cache and no network. Build the Rust library with the pinned guest once per host. Keep kernels, images and the libraries containing them out of Git. Keep the application free of implicit downloads and CLI subprocesses.

## One tested core per release

Keep the Rust core in this repository. The CLI calls the Rust API. Go and Python call the same C ABI. Keep VM behavior, defaults and compatibility checks in Rust. Language bindings own argument conversion, resource lifetimes and idiomatic errors.

Run `scripts/core.sh` once per host to build the CLI and both C library forms together. The CLI exports the guest inputs before the final Cargo build. [The build script](../scripts/core.py) checks the pins and writes `target/dist/lib/core.json`. Run `python3 scripts/sdk.py --cli target/dist/pocketbox` to create the host packages. Use `scripts/pack.sh` or `scripts/lib.sh` for just the CLI or libraries.

The workspace version in [Cargo.toml](../Cargo.toml) is the release version. [The C build](../crates/pocketbox-c/build.rs) rejects a different version in the header. Change `POCKETBOX_ABI_VERSION` for breaking C changes and update the ABI checks in both bindings. An application built through Cargo without the Core script reports `unmanaged` as its build ID.

The Core ID hashes the recorded inputs, including the normalized Rust source digest, locked dependencies, compiler, target, guest files and compiled kernel. It identifies a host build. The manifest also records the byte digests of the header and native files. Compare the release archive with the published SHA256SUMS before trusting the manifest inside.

| Boundary | Record and verify | What can reuse it |
| --- | --- | --- |
| Guest | Kernel revision and SHA-256, Alpine revision and SHA-256, matching sources and notices | All host targets can use the same raw Wasm and EROFS files. The kernel and Alpine pins can differ. |
| Native runtime | Rust revision, locked Wasmtime version, CPU engine hooks, target and compiled kernel hash | Build once per compatible host configuration. Produce the CLI and both library forms from those inputs. |
| Compatibility | C ABI revision and saved-memory version | Check bindings against the ABI. Check saved memory separately before resuming a box. |
| Packages | SDK version, exact core build ID and artifact digests | A binding-only fix can reuse the tested native files when the ABI and behavior still match. |

The [CPU hooks](../crates/pocketbox-cpu/src/patch.rs) depend on one kernel build. A new kernel requires validating those hooks, rebuilding the compiled kernel and changing [guest.json](../guest.json). [Saved memory](../src/boxes/paused.rs) names its kernel and resumes with no other. The combined build prepares the guest from the pinned inputs each time. A binding-only rebuild can [reuse a Core ZIP](api/README.md#build-the-sdks).

The [SDK tests](../scripts/sdk.py) check the packaged native files against the manifest, start a VM with an empty guest cache and open the same disk from Go, Python and Go again. The [release check](../scripts/verify_release.py) requires the same manifest within each host and matching guest pins, source digest, Wasmtime, ABI, saved-memory format and version across hosts. It allows different host build IDs. Run `python3 scripts/test_core.py` to exercise rejection of inconsistent release sets.

The browser experiment shares the raw guest with native targets. Its JavaScript host has separate compatibility and test requirements.

## Projects using or adapting unkernel

The [upstream project list](https://github.com/pithings/unkernel/issues/63) includes hosts with different deployment models. These distinctions matter for the first offline boot.

| Project | Where the kernel and userspace come from |
| --- | --- |
| [unkernel SDK](https://github.com/pithings/unkernel/blob/f0c78a3893/.github/workflows/sdk-release.yml) | npm includes a base guest. The distro manifest and optional filesystem images are separate release assets. |
| [go-linux](https://github.com/goccy/go-linux/blob/ab9d964d49/go.mod) | A pinned [linuxwasm2go](https://github.com/goccy/linuxwasm2go/blob/6f80d4309b/README.md) module supplies generated Go code for the kernel and base userspace. |
| [Roomette](https://github.com/adrianliechti/roomette/blob/771c8461ad/kernel.go) | The former go-unkernel project embeds two Wasm bundles with Go. Its [kernel sources](https://github.com/adrianliechti/roomette/blob/771c8461ad/bundle/THIRD-PARTY.md) now include project-specific patches and components adapted from unkernel. |
| [ClarkQAQ/unkernel-go](https://github.com/ClarkQAQ/unkernel-go/blob/HEAD/docs/build.md) | The build prepares a separate assets directory. SDK callers can also supply guest data. |
| [unkernel-rs Python](https://pypi.org/project/unkernel-rs/) | [CI builds wheels](https://github.com/NJannasch/unkernel-rs/blob/3638541548/.github/workflows/publish-pypi.yml). First boot downloads and verifies the pinned kernel and Alpine unless cached. |
| [Hermes plugin](https://github.com/khayyamsaleem/hermes-unkernel-plugin#pinned-downloads) | The plugin pins npm and image hashes and supports preparing files before offline use. |
| [wasmkernel](https://github.com/Aditya1404Sal/wasmkernel#readme) | A release provides a kernel set with SMP Wasm, Alpine and checksums for the Rust host. |

## Native packaging comparisons

| Project | Distribution choice | Implication for pocketbox |
| --- | --- | --- |
| [Wasmtime Go](https://github.com/bytecodealliance/wasmtime-go#readme) | Tagged releases include precompiled Rust libraries for cgo. | Keep the C ABI. A library with our embedded guest cannot be committed here. |
| [DuckDB Go](https://github.com/duckdb/duckdb-go/blob/main/go.mod) | [Host-specific imports](https://github.com/duckdb/duckdb-go-bindings/blob/main/prebuilt_windows_amd64.go) select native modules served by [go.duckdb.org](https://go.duckdb.org/libduckdb/darwin-arm64?go-get=1). | A separate module endpoint can serve generated archives without adding binaries to Git. |
| [libkrun-go](https://github.com/mishushakov/libkrun-go) | The system must provide libkrun. | This adds a manual prerequisite to the consuming app. |
| [Wasmtime Python](https://github.com/bytecodealliance/wasmtime-py/blob/main/CONTRIBUTING.md) | Build tooling stages the host shared library inside the package. | Continue bundling the native library in each platform wheel. |

## The Go modules

There are two, and neither needs cgo or a C compiler.

| Module | What it has | Where it is |
| --- | --- | --- |
| `github.com/loykin/pocketbox` | The Go code at the root of this repository. It loads the library and calls it with [purego](https://github.com/ebitengine/purego). | In Git, with the tag of the release |
| `loykin.github.io/pocketbox/native` | The shared library for each host, compressed, with its Core manifest. [scripts/gomod.py](../scripts/gomod.py) makes it of the three Core ZIPs. | In the GitHub release `go/loykin.github.io/pocketbox/native/@v` |

GitHub Pages only has [a small page](native/index.html) at the address of the second module. It leads the Go command to the release, whose tag makes the address of each file what the [Go proxy protocol](https://go.dev/ref/mod#goproxy-protocol) asks for. So no binary is in Git or on Pages.

It is one module for all hosts, as `go get` and `go mod tidy` fetch the modules of other hosts in any case. Only the library for the host goes into a program.

The root `go.mod` names the exact version of the second module. Its `replace` line applies in this repository alone, where the library is the one that was just built. The binding refuses a library with another ABI revision or Core ID. No compiler compares the Go declarations with `pocketbox.h`, so a [test](../native_test.go) does.

The workflow [Go module](../.github/workflows/go-module.yml) puts the second module there once a release of pocketbox is published. Until it is done, others cannot build the new version. If it fails, start it again: it goes on with the files that are there, and refuses others for the same version.

### Before the first version

A version that the public Go proxy has seen can never be changed. Do not ask for `github.com/loykin/pocketbox` with `go get` before v0.0.1 is published.

1. In the settings of the repository, have Pages publish the folder `/docs` of `main`. Leave immutable releases off, as all versions of the second module go into one release.
2. Start the workflow "Release" by hand, which publishes nothing.
3. Start "Go module" by hand with the version `v0.0.1-rc.1` and the number of that run. It puts a trial version there, and gets it back over Pages and the release without the public proxy.
4. Push the tag `v0.0.1`, check the draft and publish it. "Go module" runs by itself then.

## Proposed Python registry publishing

Publish one wheel per supported host and Python compatibility range under a single distribution name. Keep the same `import pocketbox` and include the guest-bearing shared library in every wheel. Check [platform tags](https://packaging.python.org/en/latest/specifications/platform-compatibility-tags/), especially the Linux glibc baseline and external dependencies with auditwheel. Test installer selection with only binary packages and a clean environment. Check project name ownership before publishing.

## Local experiment and remaining checks

`scripts/sdk.py` serves both Go modules from folders. An empty project gets them by name without a `replace` line, builds with `CGO_ENABLED=0`, and runs with an empty cache. The CI does this on Linux and Windows. What only a real release shows is GitHub Pages, the download from the release and the public Go proxy.

A separate clean Python environment installed `pocketbox` by name from a temporary local package index and ran the same example. The arm64 wheel was about 26 MiB. Neither test needed a guest cache. These tests bypassed public registries and did not verify public Go checksums, PyPI ownership or other hosts.

Before public release, verify each target on a clean runner, compare the installed SDK and native ABI versions, exercise cold startup without network access, and attach the matching [sources and notices](../README.md#licence) for every distributed guest.

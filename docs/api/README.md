# Run Linux from your program

These examples run `tr a-z A-Z` in a disposable machine. Each sends `hello` on stdin and prints `HELLO`. Reuse the machine for related commands. Start a fresh one for independent jobs.

The Go and Python libraries embed the [C API](../../crates/pocketbox-c/include/pocketbox.h) and its Linux guest. Select an SDK built for the **host** OS and CPU. Running an application needs neither the pocketbox command nor a Rust toolchain. For a browser tab, see [TypeScript](browser.md).

## Build the SDKs

For a released version, skip to [Go](#go) or [Python](#python). Otherwise start at the repository root with the [build prerequisites](../../README.md#building), Go 1.25 or newer and Python 3.9 or newer with pip and venv.

```sh
scripts/core.sh
python3 scripts/sdk.py --cli target/dist/pocketbox
```

On Windows use `python` and `target/dist/pocketbox.exe` from Git Bash. The second command builds the host packages, gets the Go modules for a separate application as if they were released and tests an installed wheel in a new virtual environment. The output goes to `target/dist/sdk`. Building the wheel may download Python build tools. Keep the [licence and source requirements](../../README.md#licence) in mind when distributing either SDK or a linked program.

To rebuild the packages without Rust, unpack a trusted, matching Core ZIP for the build host and pass the directory containing `core.json`. The following example uses macOS arm64.

```sh
unzip target/dist/sdk/pocketbox-core-darwin-arm64.zip -d target/prebuilt
python3 scripts/sdk.py --core target/prebuilt --out target/repacked
```

Check `pocketbox core-id`, `pocketbox.CoreID()` in Go and `pocketbox.core_id` in Python against the manifest. These values agree for the [same host build](../sdk-distribution.md#one-tested-core-per-release). Verify release checksums before unpacking a Core ZIP.

## Rust

```sh
cargo run --locked --release -p pocketbox --example uppercase
```

[Full example](../../examples/uppercase.rs) · [Machine API](../../src/machine.rs) · [Cargo dependency and embedding](../../README.md#in-a-rust-program)

```rust
let vm = pocketbox::Machine::plain().start()?;
let output = vm.command(["tr", "a-z", "A-Z"])
    .input("hello\n")
    .timeout(std::time::Duration::from_secs(5))
    .output()?.success()?;
print!("{}", output.text());
vm.stop()?;
```

`output()?` reports execution errors. Call `success()?` to require a successful guest exit. Keep the output before that call if you want to inspect a failing command. For a disposable copy of an existing disk, use `Machine::open("tools.qcow2").temporary().start()?`. To run a service, publish its guest port before starting, spawn the process and call `wait_for_port` before connecting.

## Go

The [Go module](../../pocketbox.go) is `github.com/loykin/pocketbox`. It needs Go 1.25 or newer, and no C compiler. In a new application directory use the following commands. Omit `go mod init` in an existing module.

```sh
go mod init example.org/myapp
go get github.com/loykin/pocketbox
```

This works from the release v0.0.1 on. It also gets the module `loykin.github.io/pocketbox/native` with the libraries for all hosts, about 80 MB. Only the one for the host you build for goes into your program.

Save this as `main.go`.

```go
package main

import (
    "context"
    "fmt"
    "log"

    "github.com/loykin/pocketbox"
)

func main() {
    vm, err := pocketbox.Start(pocketbox.Options{Memory: 256})
    if err != nil {
        log.Fatal(err)
    }
    defer vm.Stop()
    out, err := vm.Run(context.Background(), "uname", "-sm")
    if err != nil {
        panic(err)
    }
    fmt.Print(out)
}
```

Run `go mod tidy` followed by `go run .`. Expect `Linux aarch64`. `go build` makes one file, which needs no network and nothing else to be installed. `CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build` builds it for another of the [supported hosts](../../README.md).

At its first start a program unpacks the library to `lib` in the cache folder of the user, `~/.cache/pocketbox` or `%LOCALAPPDATA%\pocketbox\cache`, and uses it from there later. `POCKETBOX_CACHE_DIR` names another folder. If nothing can be kept there, each start unpacks it to a temporary folder. On macOS, a program signed with the hardened runtime also needs the entitlement `com.apple.security.cs.disable-library-validation`, unless the library is signed by the same team.

For timeouts, stdin and separate output streams see [uppercase](../../examples/go/cmd/uppercase/main.go). In this checkout the module uses the library that `scripts/lib.sh` built. After that, use `go run ./examples/go/cmd/uppercase` and `go test .`. The [Go tests](../../pocketbox_test.go) cover server ports, snapshots, backups and pause/resume.

## Python

Use the matching wheel with Python 3.9 or newer. In your application's virtual environment, install the local file. For example, on an Apple Silicon Mac use the following command.

```sh
python3 -m pip install ./pocketbox-0.0.1-py3-none-macosx_11_0_arm64.whl
```

The [Python library](../../sdk/python/pocketbox/__init__.py) loads the bundled library via `ctypes`. The [standalone example](../../examples/python-api/uppercase.py) uses the same API.

```python
from pocketbox import Machine

with Machine(memory=256, cpus=2) as vm:
    result = vm.run(["tr", "a-z", "A-Z"], input=b"hello\n", timeout_ms=5000, check=True)
    assert result.stdout == b"HELLO\n"
```

The context manager stops and frees the VM. Calls on a machine run serially and buffer both streams as bytes. With `check=False` (the default), inspect `returncode`, `stdout` and `stderr` on the returned `subprocess.CompletedProcess`. A nonzero exit with `check=True` raises `subprocess.CalledProcessError`. Native errors raise `RuntimeError`. Use `cwd`, `env` and `user` for command settings.

To reuse a disk, create it once. This example assumes a new filename.

```python
from pocketbox import Machine, create

create("demo.qcow2")
with Machine("demo.qcow2") as vm:
    vm.run(["sh", "-c", "echo saved > ~/note"], check=True)
with Machine("demo.qcow2", temporary=True) as vm:
    print(vm.run(["sh", "-c", "cat ~/note"], check=True).stdout.decode())
```

`temporary=True` discards changes made in that session. Pass `share=[Folder("./project", "/work")]` after importing `Folder` for read-only access to a host folder. Set `read_only=False` on the folder to allow writes. Use `allow_hosts=["example.org"]` to allow outbound access and `publish=[8080]` with `vm.port(8080)` to find the assigned host port. See [integration tests](../../sdk/python/tests/test_machine.py).

To run a Python script **inside** Linux, use the [Python pack recipe](../../examples/python/pocketbox.toml).

## C

Pass paths and other text as UTF-8 strings ending in a zero byte. On Windows, `main` can receive arguments in the local code page. Use `wmain` and convert each path with `WideCharToMultiByte(CP_UTF8, ...)` before passing it to Pocketbox. The [C test](../../crates/pocketbox-c/tests/test.c) shows the conversion. With MinGW, link it with `-municode`.

`scripts/lib.sh` builds the header and libraries together. Follow the [header's ownership rules](../../crates/pocketbox-c/include/pocketbox.h). A returned error string belongs to the caller. Release it with `pocketbox_string_free`. Copy output bytes by their lengths before calling `pocketbox_output_free`. Run `scripts/test-c.sh` after building to exercise the bindings.

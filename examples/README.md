# Examples

Start with the [offline log checker](../docs/guide/pack.md) or [build it from a Dockerfile](../docs/guide/docker.md). To embed Linux, try [Rust, Go or Python](../docs/api/README.md). To run the same guest in a tab, see [the TypeScript experiment](../docs/api/browser.md).

Recipes for [a program of your own](#a-program-of-your-own), for agents in a VM of their own, [one for x86-64 programs](#programs-for-x86-64), [tests with a database](#a-database-for-every-test), and [a package for Go](#from-go). The agents log in with your subscription as they do outside, no API key needed, and see only the folder they were started in and the hosts in the recipe.

These are examples of how to use pocketbox, not a part of it. The programs are downloaded from their makers when you run `pocketbox pack`, in the versions named in the recipe, and have their own licences and terms: check those before you pass on an executable with one inside, or let it work for others.

## A program of your own

A Python program with its Python in one executable, packed step by step:

```sh
cd examples/python
pocketbox pack                       # downloads Python from Alpine the first time
./pybox you
```

Change `src/main.py` and pack again: Python is not installed again, only what comes after the change is done.

## Codex

```sh
cd examples/codex
pocketbox pack                       # downloads 144 MB the first time
./codexbox login --device-auth       # once: open the address, enter the code
./codexbox
```

It asks nothing before it runs commands and changes files (`config.toml`), so commit your work before you start it in a folder that matters. Without the screen, for scripts and cron:

```sh
./codexbox exec --skip-git-repo-check "what is in this folder?"
```

## Claude Code

```sh
cd examples/claude
pocketbox pack                       # downloads 157 MB the first time
./claudebox auth login               # once: open the address, paste the code
./claudebox
```

## Good to know

- To work on a project, start the executable from its folder: `cd ~/project && ~/boxes/codexbox`. Inside that is always `/work`, so a program that remembers which folders to trust does not tell one project from another.
- The login belongs to the executable at its path. Making it again in the same place keeps the login; moving it means logging in again.
- `./codexbox resume --last` and `./claudebox --continue` go on with the last conversation.
- One executable runs once at a time.
- There is no `git`, Node or compiler inside. Add them with `run = ["apk add git nodejs"]` and `alpinelinux.org` in `build.allow-hosts`, and the hosts the agent needs for its work in `start.allow-hosts`.
- For another version change it in the recipe, with its checksum. The Linux inside is arm64 with musl on every system.

## Programs for x86-64

The Linux inside is arm64. Programs for x86-64 Linux run in it all the same, translated by its kernel. A static one needs nothing else. For others the libraries of x86-64 are installed when the first one starts:

```sh
pocketbox exec -m .:/work -w /work --allow-host dl-cdn.alpinelinux.org -- ./program
```

This recipe has the libraries in the executable, for use without a network:

```sh
cd examples/x86
pocketbox pack                       # makes it 4 MB larger
./x86box exec -m ~/project:/work -w /work -- ./program
```

It is slower than a program for arm64, mostly 2 to 40 times in what we measured, on x64 computers too: [numbers](../docs/x64-speed.md#x86-64-programs-without-qemu). Take the program for arm64 where there is one. Static programs and those for musl fit best. Those for glibc, as most distributions have it, run on a layer over musl, gcompat, which does not have everything. Large programs we have not tried.

## Chat page

A page in the browser for `codexbox`, with Python 3 and nothing else:

```sh
cd examples/chat-ui
python3 server.py --work ~/project   # then open http://localhost:8765
```

It shows how another program uses such an executable: `codexbox --pocketbox exec … -- codex exec --json`, one JSON event a line. The folder is read-only until you tick the box. The page has no login and is for this computer only.

## A database for every test

[testing](testing) is a Rust project whose tests start a [Valkey](https://valkey.io) each, the free Redis, without Docker:

```sh
cd examples/testing
pocketbox embed-files guest                                # the Linux for the build
pocketbox new valkey.qcow2 --allow-host alpinelinux.org
pocketbox valkey.qcow2 --no-work sudo apk add valkey valkey-cli
cargo test
```

The tests run at the same time, each with its own port and data, and leave the box as it was made. For another server make another box in the same way.

## From Go

The [example](go/cmd/uppercase/main.go) imports the [Go module](../pocketbox.go). For a separate project, see [installing the Go SDK](../docs/api/README.md#go). From the repository root, use cgo and a C compiler.

```sh
scripts/lib.sh
go run ./examples/go/cmd/uppercase
go test -v .
```

On macOS and Linux the library becomes a part of the program, which stays one file. On Windows Go can only use the DLL, which has to be next to the program. To use the hypervisor of a Mac, sign the program: `codesign --force --sign - --entitlements scripts/pocketbox.entitlements PROGRAM`.

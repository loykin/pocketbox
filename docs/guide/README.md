# Run your first command

[Download](../../README.md#download) the file for your system. These examples call it `pocketbox` on your PATH. From a source checkout, run `scripts/pack.sh` and then `export PATH="$PWD/target/dist:$PATH"`. On Windows you can start with `.\pocketbox-windows-x64.exe exec -- uname -sm` in PowerShell.

```sh
pocketbox exec -- uname -sm
printf 'hello\n' | pocketbox exec --stdin -- tr a-z A-Z
```

Expect `Linux aarch64` and `HELLO`. The architecture belongs to the guest, even on an x64 computer. Each `exec` starts fresh. Use [a box](boxes.md) to keep changes.

Arguments after `--` belong to the program. Use `sh -c` for guest pipes and redirects. Single quotes keep the host shell from expanding guest variables. Pass untrusted text on stdin.

## Work on host files

In an empty folder, try a file the guest can only read.

```sh
mkdir project
echo before > project/note
pocketbox exec -m ./project:/work:ro -w /work -- cat note
```

`-m` names a host directory, a guest path and an access mode. For `exec`, `-w` is the working directory **inside Linux**. With no mount, `exec` has no project directory.

Preview a write in a temporary layer. The change list goes to stderr. The host still prints `before`.

```sh
pocketbox exec -m ./project:/work:cow -w /work --show-diff -- sh -c 'echo after > note'
cat project/note
```

To apply it, run the command again with `--commit-cow`. This is a new execution. Check that it is safe to repeat. Changes reach the host on success. With `:rw` writes reach the host immediately, even if the command later fails.

```sh
pocketbox exec -m ./project:/work:cow -w /work --commit-cow -- sh -c 'echo after > note'
cat project/note
```

Expect `after`. Share only the directory you need. Read [isolation](../isolation.md) for the limits.

## Use the result in a script

```sh
pocketbox exec --json --timeout-ms 5000 -- sh -c 'echo ok; echo warning >&2'
```

Inspect `stdout`, `stderr`, `exit_code` and `signal`. Use ordinary output for binary data. The command timeout defaults to 30 seconds. `--vm-timeout-ms` limits the VM as a whole. Use `pocketbox exec --help` to check the options in your build.

Next, [keep a Linux environment](boxes.md), [pack a program](pack.md) or [call the API](../api/README.md).

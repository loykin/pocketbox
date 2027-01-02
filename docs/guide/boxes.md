# Save and recover a box

Run these commands from an empty folder. A box keeps its Linux disk in a qcow2 file. A new boot clears `/tmp`. Host files shared at `/work` stay on the host.

**By default, opening a box can share the current directory read-write.** Use `--no-work` to keep it private. On `open`, `-w DIR` selects a host folder for `/work`. Add `--read-only` to prevent guest writes there.

## Roll back a change

```sh
pocketbox new demo.qcow2
pocketbox open demo.qcow2 --no-work -- sh -c 'echo first > ~/note'
pocketbox snapshot demo.qcow2 good
pocketbox open demo.qcow2 --no-work -- sh -c 'echo second > ~/note'
pocketbox restore demo.qcow2 good
pocketbox open demo.qcow2 --no-work -- sh -c 'cat ~/note'
```

The last command prints `first`. To undo the restore, restore `before-restore`. A snapshot is inside the same file. Losing that file also loses the snapshots.

## Recover into another file

Wait for all commands to exit before taking snapshots, copying or backing up. Check with `pocketbox status demo.qcow2`.

```sh
mkdir backups
pocketbox backup demo.qcow2 backups
pocketbox backup backups/demo
pocketbox fetch backups/demo recovered.qcow2
pocketbox open recovered.qcow2 --no-work -- sh -c 'cat ~/note'
```

Expect `first` again. Keep real backups on separate storage. They can contain credentials, deleted files in snapshots and paused memory. See [S3 and retention](../../README.md#boxes).

## Connect to a running box

Publish a port on loopback and run a TCP echo service in one terminal.

```sh
pocketbox new server.qcow2 -p 18080:8080
pocketbox open server.qcow2 --no-work -- nc -lk -p 8080 -e cat
```

In another terminal in the same directory, check for `hello` and stop the box.

```sh
pocketbox status server.qcow2
python3 -c 'import socket; s=socket.create_connection(("127.0.0.1",18080),5); s.sendall(b"hello"); print(s.makefile("rb").read(5))'
pocketbox stop server.qcow2
```

Other commands opened on a running box join it with its existing mounts and network settings. Publishing a port allows incoming connections. Give outgoing access separately with `--allow-host`. See [isolation](../isolation.md).

To continue a long job later, use `pocketbox pause server.qcow2` while it runs and `pocketbox resume server.qcow2` with the same kernel. The original command exits with status 147. Reconnect clients after resuming. Read the [upgrade notes](../migration/v0.0.1.md) before changing kernels.

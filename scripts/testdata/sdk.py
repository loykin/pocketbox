"""Open the Go consumer's disk from the installed wheel, then write back to it."""

import sys

import pocketbox

print(pocketbox.__version__, pocketbox.abi_version, pocketbox.core_id, pocketbox.guest)
disk, folder = sys.argv[1:]
with pocketbox.Machine(disk, memory=256, share=[pocketbox.Folder(folder, "/work")]) as vm:
    if vm.run(["cat", "/work/marker"], check=True).stdout != b"mounted\n":
        raise RuntimeError("unexpected mounted file")
    result = vm.run(["sh", "-c", "cat ~/note"], check=True)
    if result.stdout != b"go\n":
        raise RuntimeError(f"unexpected box contents {result.stdout!r}")
    vm.run(["sh", "-c", "echo python >> ~/note"], check=True)

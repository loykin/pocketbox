"""Open the Go consumer's disk from the installed wheel, then write back to it."""

import pocketbox

print(pocketbox.__version__, pocketbox.abi_version, pocketbox.core_id, pocketbox.guest)
with pocketbox.Machine("shared.qcow2", memory=256) as vm:
    result = vm.run(["sh", "-c", "cat ~/note"], check=True)
    if result.stdout != b"go\n":
        raise RuntimeError(f"unexpected box contents {result.stdout!r}")
    vm.run(["sh", "-c", "echo python >> ~/note"], check=True)

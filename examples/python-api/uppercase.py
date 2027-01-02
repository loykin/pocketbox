import sys

from pocketbox import Machine

with Machine() as vm:
    result = vm.run(["tr", "a-z", "A-Z"], input=b"hello\n", check=True)
    sys.stdout.buffer.write(result.stdout)

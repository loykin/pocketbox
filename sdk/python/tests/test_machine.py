import subprocess
import tempfile
import unittest
from importlib.metadata import version
from pathlib import Path

import pocketbox


class MachineTest(unittest.TestCase):
    def test_commands(self):
        self.assertEqual(pocketbox.__version__, version("pocketbox"))
        with pocketbox.Machine(memory=256, cpus=2) as vm:
            data = b"hello\x00world\n" * 8192
            result = vm.run(["cat"], input=data, check=True)
            self.assertEqual(result.stdout, data)
            result = vm.run(["sh", "-c", 'echo "$PWD $KEY"; echo error >&2; exit 7'],
                            cwd="/tmp", env={"KEY": "a=b"})
            self.assertEqual((result.stdout, result.stderr, result.returncode),
                             (b"/tmp a=b\n", b"error\n", 7))
            with self.assertRaises(subprocess.CalledProcessError) as failed:
                vm.run(["false"], check=True)
            self.assertEqual(failed.exception.returncode, 1)
            with self.assertRaises(ValueError):
                vm.run(["echo", "a\0b"])
            with self.assertRaises(ValueError):
                vm.run(["cat"], timeout_ms=-1)
        vm.close()
        with self.assertRaises(RuntimeError):
            vm.run(["true"])

    def test_folder_and_port(self):
        with tempfile.TemporaryDirectory() as folder:
            Path(folder, "note").write_text("original")
            share = pocketbox.Folder(folder, "/work")
            with pocketbox.Machine(memory=256, share=[share], publish=[8080]) as vm:
                self.assertGreater(vm.port(8080), 0)
                with self.assertRaises(RuntimeError):
                    vm.port(9999)
                self.assertEqual(vm.run(["cat", "/work/note"]).stdout, b"original")
                self.assertNotEqual(vm.run(["sh", "-c", "echo changed > /work/note"]).returncode, 0)

    def test_disk(self):
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "demo.qcow2")
            pocketbox.create(file)
            with self.assertRaises(RuntimeError):
                pocketbox.create(file)
            with pocketbox.Machine(file, memory=256) as vm:
                vm.run(["sh", "-c", "echo saved > ~/note"], check=True)
            with pocketbox.Machine(file, memory=256, temporary=True) as vm:
                vm.run(["sh", "-c", "echo scratch > ~/note"], check=True)
            with pocketbox.Machine(file, memory=256) as vm:
                self.assertEqual(vm.run(["sh", "-c", "cat ~/note"]).stdout, b"saved\n")


if __name__ == "__main__":
    unittest.main()

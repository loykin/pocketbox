"""Release checks using tiny stand-ins. No guest, native compiler or network required."""

import json
import tempfile
import unittest
import zipfile
from pathlib import Path

from core import digest, identity, library_names, verify
from verify_release import EXECUTABLES, TARGETS, verify_release


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name)
        for name in ["pocketbox-notices.txt", "pocketbox-sources.tar", *EXECUTABLES.values()]:
            (self.folder / name).write_bytes(b"fixture")
        for target in TARGETS:
            self.write_host(target)

    def write_host(self, target, abi=1, only_go=False):
        host = TARGETS[target]
        inputs = dict(target=target, version="0.0.1", abi=abi, guest={}, paused_format=3,
                      source_id="example", wasmtime="example", compiled_kernel_sha256=host)
        manifest = dict(schema=1, inputs=inputs, core_id=identity(inputs))
        archives = {f"pocketbox-go-{host}.zip": "pocketbox/target/dist/go/"}
        if not only_go:
            archives[f"pocketbox-core-{host}.zip"] = ""
            archives[f"pocketbox-{host}.whl"] = "pocketbox/"
        for name, prefix in archives.items():
            with zipfile.ZipFile(self.folder / name, "w") as archive:
                archive.writestr(prefix + "core.json", json.dumps(manifest))

    def test_different_host_ids_are_expected(self):
        verify_release(self.folder, "v0.0.1")

    def test_mixed_package(self):
        self.write_host(next(iter(TARGETS)), abi=2, only_go=True)
        with self.assertRaisesRegex(ValueError, "SDKs do not match"):
            verify_release(self.folder, "v0.0.1")

    def test_mixed_abi(self):
        self.write_host(next(iter(TARGETS)), abi=2)
        with self.assertRaisesRegex(ValueError, "compatibility mismatch"):
            verify_release(self.folder, "v0.0.1")

    def test_wrong_tag(self):
        with self.assertRaisesRegex(ValueError, "Wrong target or tag"):
            verify_release(self.folder, "v0.0.2")

    def test_missing_sources(self):
        (self.folder / "pocketbox-sources.tar").unlink()
        with self.assertRaisesRegex(ValueError, "Missing"):
            verify_release(self.folder, "v0.0.1")

    def test_modified_library(self):
        artifacts = {}
        for name in library_names() + ["pocketbox.h"]:
            file = self.folder / name
            file.write_bytes(b"library")
            artifacts[name] = digest(file)
        manifest = dict(schema=1, inputs={}, core_id=identity({}), artifacts=artifacts)
        (self.folder / "core.json").write_text(json.dumps(manifest))
        verify(self.folder)
        (self.folder / library_names()[0]).write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "Core artifact mismatch"):
            verify(self.folder)


if __name__ == "__main__":
    unittest.main()

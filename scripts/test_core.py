"""Release checks using tiny stand-ins. No guest, native compiler or network required."""

import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

from core import ROOT, digest, identity, library_names, verify
from sizes import report
from verify_release import EXECUTABLES, TARGETS, verify_go_mod, verify_release


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name)
        for name in ["pocketbox-notices.txt", "pocketbox-sources.tar", *EXECUTABLES.values()]:
            (self.folder / name).write_bytes(b"fixture")
        for target in TARGETS:
            self.write_host(target)

    def write_host(self, target, abi=1, only_wheel=False):
        host = TARGETS[target]
        inputs = dict(target=target, version="0.0.1", abi=abi, guest={}, paused_format=3,
                      source_id="example", wasmtime="example", compiled_kernel_sha256=host)
        manifest = dict(schema=1, inputs=inputs, core_id=identity(inputs))
        archives = {f"pocketbox-{host}.whl": "pocketbox/"}
        if not only_wheel:
            archives[f"pocketbox-core-{host}.zip"] = ""
        for name, prefix in archives.items():
            with zipfile.ZipFile(self.folder / name, "w") as archive:
                archive.writestr(prefix + "core.json", json.dumps(manifest))

    def test_different_host_ids_are_expected(self):
        verify_release(self.folder, "v0.0.1")

    def test_mixed_package(self):
        self.write_host(next(iter(TARGETS)), abi=2, only_wheel=True)
        with self.assertRaisesRegex(ValueError, "wheel does not match"):
            verify_release(self.folder, "v0.0.1")

    def test_mixed_abi(self):
        self.write_host(next(iter(TARGETS)), abi=2)
        with self.assertRaisesRegex(ValueError, "compatibility mismatch"):
            verify_release(self.folder, "v0.0.1")

    def test_distribution_sizes(self):
        baseline = self.folder / "sizes.json"
        cli = self.folder / "cli"
        cli.write_bytes(b"12")
        first = io.StringIO()
        report({"CLI": cli}, baseline, first, "abc")
        self.assertIn("| CLI | 2 | 0.00 | — |", first.getvalue())
        cli.write_bytes(b"12345")
        next_run = io.StringIO()
        report({"CLI": cli}, baseline, next_run, "def")
        self.assertIn("main at `abc`", next_run.getvalue())
        self.assertIn("| CLI | 5 | 0.00 | +3 |", next_run.getvalue())
        self.assertEqual(json.loads(baseline.read_text())["commit"], "def")

    def test_go_mod(self):
        text = (ROOT / "go.mod").read_text(encoding="utf-8")
        version = re.search(r'^version = "([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8"), re.M)
        verify_go_mod(text, "v" + version[1])
        with self.assertRaisesRegex(ValueError, "go.mod does not require"):
            verify_go_mod(text, "v9.9.9")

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


# One release in a folder, and FAIL names the file whose upload does not work.
GH = """#!/bin/sh
set -eu
case "$1 $2" in
"api "*) [ ! -d "$STORE" ] || { echo "$TAG"; ls "$STORE"; } ;;
"release create") mkdir "$STORE" ;;
"release upload")
    shift 3
    for file; do
        [ "$file" != --clobber ] || continue
        [ "$(basename "$file")" != "${FAIL:-}" ] || exit 1
        cp "$file" "$STORE"
    done ;;
"release download") cp "$STORE/$7" "$STORE/$9" "$5" ;;
*) exit 2 ;;
esac
"""


@unittest.skipIf(sys.platform == "win32", "only a workflow on Linux runs it")
class GoModuleTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.store = self.work / "store"
        (self.work / "gh").write_text(GH)
        (self.work / "gh").chmod(0o755)

    def put(self, version, content, fail=""):
        made = self.work / "made"
        made.mkdir(exist_ok=True)
        for end in ["zip", "mod", "info"]:
            # The time in the .info is another each time.
            (made / f"{version}.{end}").write_text(content if end != "info" else os.urandom(4).hex())
        env = dict(os.environ, PATH=f"{self.work}{os.pathsep}{os.environ['PATH']}", FAIL=fail,
                   STORE=str(self.store), TAG="go/loykin.github.io/pocketbox/native/@v",
                   GH_REPO="example/example", GITHUB_SHA="0")
        script = ROOT / "scripts/release/go-module.sh"
        return subprocess.run([script, version, made], env=env, capture_output=True).returncode == 0

    def test_goes_on_after_any_failure(self):
        for number, end in enumerate(["zip", "mod", "info"]):
            version = f"v0.0.{number}"
            self.assertFalse(self.put(version, "one", fail=f"{version}.{end}"))
            self.assertTrue(self.put(version, "two"))
            self.assertEqual((self.store / f"{version}.zip").read_text(), "two")
        self.assertFalse(self.put("v0.0.3", "one", fail="list"))
        info = (self.store / "v0.0.3.info").read_text()
        self.assertTrue(self.put("v0.0.3", "one"))
        self.assertEqual((self.store / "v0.0.3.info").read_text(), info)
        self.assertEqual((self.store / "list").read_text().split(),
                         ["v0.0.0", "v0.0.1", "v0.0.2", "v0.0.3"])

    def test_never_changes_a_version(self):
        self.assertTrue(self.put("v0.0.1", "one"))
        self.assertFalse(self.put("v0.0.1", "two"))
        self.assertEqual((self.store / "v0.0.1.zip").read_text(), "one")


if __name__ == "__main__":
    unittest.main()

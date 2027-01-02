"""Build a platform-specific Python wheel after scripts/lib.sh."""

import json
import os
import platform
import shutil
import sys
from pathlib import Path

from setuptools import Distribution, setup
from setuptools.command.build_py import build_py
try:
    from setuptools.command.bdist_wheel import bdist_wheel
except ImportError:
    from wheel.bdist_wheel import bdist_wheel

default = Path(__file__).resolve().parents[2] / "target/dist/lib"
native = Path(os.environ.get("POCKETBOX_LIB_DIR", default))
version = json.loads((native / "core.json").read_text())["inputs"]["version"]
library = {"darwin": "libpocketbox_c.dylib", "win32": "pocketbox_c.dll"}.get(
    sys.platform, "libpocketbox_c.so"
)


class NativeDistribution(Distribution):
    def has_ext_modules(self):
        return True


class Build(build_py):
    def run(self):
        super().run()
        source = native / library
        if not source.is_file():
            raise RuntimeError("Run scripts/lib.sh before building the Python package")
        for path in (source, native / "core.json"):
            shutil.copyfile(path, Path(self.build_lib) / "pocketbox" / path.name)


class Wheel(bdist_wheel):
    def get_tag(self):
        # ctypes has no CPython ABI dependency. Apple's Python may itself be
        # universal even though the bundled Rust library is arm64 only.
        if sys.platform == "darwin" and platform.machine() == "arm64":
            return "py3", "none", "macosx_11_0_arm64"
        return "py3", "none", super().get_tag()[2]


setup(
    name="pocketbox",
    version=version,
    description="Run Linux commands in a VM embedded in Python",
    url="https://github.com/loykin/pocketbox",
    python_requires=">=3.9",
    packages=["pocketbox"],
    distclass=NativeDistribution,
    cmdclass={"build_py": Build, "bdist_wheel": Wheel},
)

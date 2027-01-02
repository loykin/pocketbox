"""Check the whole set of host artifacts before a draft is created."""

import json
import sys
import zipfile
from pathlib import Path

from core import ROOT, identity
from gomod import MODULE
from sdk import TARGETS

EXECUTABLES = {"darwin-arm64": "pocketbox-macos-arm64",
               "linux-amd64": "pocketbox-linux-x64",
               "windows-amd64": "pocketbox-windows-x64.exe"}


def read_manifest(archive):
    with zipfile.ZipFile(archive) as package:
        name, = (n for n in package.namelist() if n.split("/")[-1] == "core.json")
        manifest = json.loads(package.read(name))
    if manifest["schema"] != 1 or identity(manifest["inputs"]) != manifest["core_id"]:
        raise ValueError(f"Invalid manifest in {archive}")
    return manifest


def verify_release(folder, tag):
    common = None
    expected = {"pocketbox-notices.txt", "pocketbox-sources.tar"}
    wheels = {}
    for path in folder.glob("*.whl"):
        manifest = read_manifest(path)
        host = TARGETS[manifest["inputs"]["target"]]
        if host in wheels:
            raise ValueError(f"Multiple wheels for {host}")
        wheels[host] = manifest
        expected.add(path.name)
    for target, host in TARGETS.items():
        core = f"pocketbox-core-{host}.zip"
        expected.update([core, EXECUTABLES[host]])
        manifest = read_manifest(folder / core)
        if manifest != wheels.get(host):
            raise ValueError(f"The wheel does not match the {host} core")
        inputs = manifest["inputs"]
        if inputs["target"] != target or "v" + inputs["version"] != tag:
            raise ValueError(f"Wrong target or tag for {core}")
        shared = {k: inputs[k] for k in
                  ("version", "abi", "guest", "paused_format", "source_id", "wasmtime")}
        if common is not None and common != shared:
            raise ValueError(f"Core source or compatibility mismatch for {host}")
        common = shared
    actual = {p.name for p in folder.iterdir() if p.is_file() and p.stat().st_size}
    if expected != actual:
        raise ValueError(f"Missing or unexpected release files: {expected ^ actual}")


def verify_go_mod(text, tag):
    """What a tag says of its Go module cannot be changed any more."""
    if f"\t{MODULE} {tag}\n" not in text:
        raise ValueError(f"go.mod does not require {MODULE} {tag}")


if __name__ == "__main__":
    verify_go_mod((ROOT / "go.mod").read_text(encoding="utf-8"), sys.argv[2])
    verify_release(Path(sys.argv[1]), sys.argv[2])

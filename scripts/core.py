"""Record the exact guest and host inputs consumed by the native SDK build."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "target/dist"
HEADER = ROOT / "crates/pocketbox-c/include/pocketbox.h"
EMBED = ROOT / "target/embed"


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def identity(data):
    return hashlib.sha256(json.dumps(data, sort_keys=True).encode()).hexdigest()


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def value(pattern, text):
    match = re.search(pattern, text, re.MULTILINE)
    if not match:
        raise ValueError(f"Missing build input matching {pattern}")
    return match.group(1)


def inputs():
    # The canonical versions stay with their owners. Reject drift in mirrored pins.
    workspace = read("Cargo.toml").split("[workspace.package]", 1)[1]
    version = value(r'^version = "([^"]+)"', workspace)
    header = read(HEADER)
    if version != value(r'^#define POCKETBOX_VERSION "([^"]+)"', header):
        raise ValueError("C header version differs from Cargo.toml")
    pins = read("third_party/unkernel-rs/src/cache.rs")
    sources = read("scripts/release/guest.txt")
    guest = {}
    for name, component, pin, revision in [
        ("unkernel.wasm", "unkernel", "DEFAULT_BUNDLE_SHA256", "DEFAULT_UNKERNEL_VERSION"),
        ("alpine.erofs", "userspace", "DEFAULT_ALPINE_SHA256", "DISTRO_VERSION"),
    ]:
        sha = value(rf'const {pin}: &str =\s*"([0-9a-f]{{64}})"', pins)
        commit = value(rf"^git {component} ([a-f0-9]{{40}}) ", sources)
        tag = value(rf'const {revision}: &str = "([^"]+)"', pins)
        if not commit.startswith(tag.split("-")[-1]) or digest(EMBED / name) != sha:
            raise ValueError(f"{name} does not match the pinned guest or source revision")
        guest[name] = dict(version=tag, commit=commit, sha256=sha)
    script = read("scripts/kernel.sh")
    if (value(r"^pin=(\w+)", script) != guest["unkernel.wasm"]["sha256"]
            or value(r"^release=(\S+)", script) != value(r'const KERNEL_RELEASE: &str = "([^"]+)"', pins)):
        raise ValueError("scripts/kernel.sh disagrees with the VM kernel pin")

    paths = ["Cargo.toml", "Cargo.lock", "build.rs", ".cargo/config.toml",
             "crates/pocketbox-c/include/pocketbox.h"]
    for base in [".", "crates/pocketbox-c", "crates/pocketbox-cpu", "crates/pocketbox-host",
                 "third_party/unkernel-rs"]:
        folder = ROOT / base
        for pattern in ("Cargo.toml", "build.rs", "src/**/*.rs"):
            paths.extend(p.relative_to(ROOT).as_posix() for p in folder.glob(pattern))
    # Normalize text checkouts so the source identity is comparable across hosts.
    source_id = identity({p: hashlib.sha256(read(p).encode()).hexdigest() for p in set(paths)})
    rustc = subprocess.check_output(["rustc", "-vV"], text=True)
    return dict(
        version=version,
        abi=int(value(r"^#define POCKETBOX_ABI_VERSION (\d+)", header)),
        paused_format=int(value(r"^const VERSION: u32 = (\d+)", read("src/boxes/paused.rs"))),
        wasmtime=value(r'^name = "wasmtime"\nversion = "([^"]+)"', read("Cargo.lock")),
        guest=guest, source_id=source_id,
        compiled_kernel_sha256=digest(EMBED / "kernel.cwasm"),
        target=value(r"^host: (\S+)", rustc), rustc=rustc.splitlines()[0],
        rustflags_sha256=identity({k: v for k, v in os.environ.items()
                                   if k == "RUSTFLAGS" or k.endswith("_RUSTFLAGS")}),
    )


def library_names():
    if sys.platform == "win32":
        return ["pocketbox_c.dll", "pocketbox_c.lib", "pocketbox_c.dll.lib"]
    shared = "libpocketbox_c.dylib" if sys.platform == "darwin" else "libpocketbox_c.so"
    return [shared, "libpocketbox_c.a"]


def stage(build_id):
    data = inputs()
    if identity(data) != build_id:
        raise ValueError("Core inputs changed during compilation")
    lib = DIST / "lib"
    go = DIST / "go"
    for folder in (lib, go):
        folder.mkdir(parents=True, exist_ok=True)
        shutil.copy2(HEADER, folder)
    names = library_names()
    for name in names:
        shutil.copy2(ROOT / "target/release" / name, lib)
    link = names[0] if sys.platform == "win32" else names[1]
    shutil.copy2(lib / link, go)
    artifacts = {name: digest(lib / name) for name in names + ["pocketbox.h"]}
    manifest = dict(schema=1, core_id=build_id, inputs=data, artifacts=artifacts)
    (lib / "core.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    print(f"Core {data['version']} ({data['target']}) {build_id}")


def verify(lib):
    manifest = json.loads((lib / "core.json").read_text())
    if manifest["schema"] != 1 or identity(manifest["inputs"]) != manifest["core_id"]:
        raise ValueError("Invalid core manifest")
    for name in library_names() + ["pocketbox.h"]:
        if digest(lib / name) != manifest["artifacts"][name]:
            raise ValueError(f"Core artifact mismatch: {name}")
    return manifest


if __name__ == "__main__":
    if sys.argv[1:] == ["id"]:
        print(identity(inputs()))
    elif len(sys.argv) == 3 and sys.argv[1] == "stage":
        stage(sys.argv[2])
    else:
        raise SystemExit("usage: core.py id | stage CORE_ID")

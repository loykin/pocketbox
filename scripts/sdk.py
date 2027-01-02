"""Package a prebuilt core for Go and Python and exercise both as independent consumers."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

from core import DIST, ROOT, library_names, verify

MODULE = "github.com/loykin/pocketbox"
TARGETS = {
    "aarch64-apple-darwin": "darwin-arm64",
    "x86_64-unknown-linux-gnu": "linux-amd64",
    "x86_64-pc-windows-msvc": "windows-amd64",
}


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def package(out, native, manifest):
    data = manifest["inputs"]
    host = "-".join(subprocess.check_output(["go", "env", "GOOS", "GOARCH"], text=True).split())
    if TARGETS.get(data["target"]) != host:
        raise ValueError(f"Cannot package {data['target']} for {host}")
    shared = library_names()[0]
    link = shared if sys.platform == "win32" else "libpocketbox_c.a"
    core = out / f"pocketbox-core-{host}.zip"
    with zipfile.ZipFile(core, "w", zipfile.ZIP_DEFLATED) as sdk:
        for name in ["core.json", "pocketbox.h", *library_names()]:
            sdk.write(native / name, name)
        for name in ["LICENSE", "THIRD-PARTY.md"]:
            sdk.write(ROOT / name, name)

    archive = out / f"pocketbox-go-{host}.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as sdk:
        for name in ["go.mod", "pocketbox.go", "LICENSE", "THIRD-PARTY.md"]:
            sdk.write(ROOT / name, "pocketbox/" + name)
        for name in ["core.json", "pocketbox.h", link]:
            sdk.write(native / name, "pocketbox/target/dist/go/" + name)

    env = dict(os.environ, POCKETBOX_LIB_DIR=str(native))
    run(sys.executable, "-m", "pip", "wheel", "--no-deps", "-w", out,
        ROOT / "sdk/python", env=env)
    wheel, = out.glob("*.whl")
    for file, prefix, names in [
        (core, "", list(manifest["artifacts"])),
        (archive, "pocketbox/target/dist/go/", ["pocketbox.h", link]),
        (wheel, "pocketbox/", [shared]),
    ]:
        with zipfile.ZipFile(file) as sdk:
            if file == wheel:
                # Older setuptools puts the package under .data/purelib/.
                member, = (p for p in sdk.namelist() if p.endswith("pocketbox/core.json"))
                prefix = member.removesuffix("core.json")
            if json.loads(sdk.read(prefix + "core.json")) != manifest:
                raise ValueError(f"Wrong core manifest in {file}")
            for name in names:
                if hashlib.sha256(sdk.read(prefix + name)).hexdigest() != manifest["artifacts"][name]:
                    raise ValueError(f"Wrong {name} in {file}")
    return core, archive, wheel


def test(work, archive, wheel, manifest):
    with zipfile.ZipFile(archive) as sdk:
        sdk.extractall(work)
    env = dict(os.environ, GOWORK="off", GOPROXY="off", CGO_ENABLED="1",
               POCKETBOX_CACHE_DIR=str(work / "cache"), UNKERNEL_RS_CACHE_DIR=str(work / "cache"),
               POCKETBOX_DATA_DIR=str(work / "data"))
    if sys.platform == "win32":
        env["PATH"] = str(work / "pocketbox/target/dist/go") + os.pathsep + env["PATH"]
    app = work / "app"
    app.mkdir()
    shutil.copyfile(ROOT / "examples/go/cmd/uppercase/main.go", app / "main.go")
    run("go", "mod", "init", "example.org/consumer", cwd=app, env=env)
    run("go", "mod", "edit", "-replace=" + MODULE + "=../pocketbox", cwd=app, env=env)
    run("go", "mod", "tidy", cwd=app, env=env)
    result = subprocess.check_output(["go", "run", "."], cwd=app, env=env)
    if result != b"HELLO\n":
        raise RuntimeError(f"Unexpected Go output: {result!r}")

    venv = work / "venv"
    run(sys.executable, "-m", "venv", venv)
    python = venv / ("Scripts/python.exe" if sys.platform == "win32" else "bin/python")
    run(python, "-m", "pip", "install", "--no-index", wheel, cwd=app)
    run(python, "-I", ROOT / "sdk/python/tests/test_machine.py", "-v", cwd=app, env=env)

    fixtures = ROOT / "scripts/testdata"
    shutil.copyfile(fixtures / "sdk.go", app / "main.go")
    consumer = app / ("consumer.exe" if sys.platform == "win32" else "consumer")
    run("go", "build", "-o", consumer, ".", cwd=app, env=env)
    data = manifest["inputs"]
    expected = f"{data['version']} {data['abi']} {manifest['core_id']} {data['guest']['release']}"
    for cmd in ([consumer, "create"], [python, "-I", fixtures / "sdk.py"], [consumer, "read"]):
        actual = subprocess.check_output(cmd, cwd=app, env=env, text=True, timeout=120).strip()
        if actual != expected:
            raise RuntimeError(f"{cmd[0]} reported {actual!r}, expected {expected!r}")
    print(f"Go -> Python -> Go passed with core {expected}")
    if (work / "cache").exists():
        raise RuntimeError("SDK used the guest cache")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", type=Path, default=DIST / "lib", help="unpacked core directory")
    parser.add_argument("--cli", type=Path, help="also check the CLI from a combined build")
    parser.add_argument("--out", type=Path, default=DIST / "sdk")
    args = parser.parse_args()
    native = args.core.resolve()
    manifest = verify(native)
    if args.cli:
        if subprocess.check_output([args.cli.resolve(), "core-id"], text=True).strip() != manifest["core_id"]:
            raise ValueError("The CLI and SDKs use different core builds")
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        core, archive, wheel = package(work, native, manifest)
        test(work, archive, wheel, manifest)
        args.out.mkdir(parents=True, exist_ok=True)
        for artifact in (core, archive, wheel):
            print(shutil.copy2(artifact, args.out))

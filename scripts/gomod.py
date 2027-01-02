"""The Go module with the library for each host, which the module at the root of this repository uses.

`go get` finds it over docs/native/index.html, and its files in a release, see
docs/sdk-distribution.md.
"""

import argparse
import datetime
import gzip
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ROOT_MODULE = "github.com/loykin/pocketbox"
MODULE = "loykin.github.io/pocketbox/native"
HOSTS = {
    "aarch64-apple-darwin": ("darwin-arm64", "libpocketbox_c.dylib"),
    "x86_64-unknown-linux-gnu": ("linux-amd64", "libpocketbox_c.so"),
    "x86_64-pc-windows-msvc": ("windows-amd64", "pocketbox_c.dll"),
}
GO_MOD = f"module {MODULE}\n\ngo 1.21\n"
COMMON = '''// Package native has the library of pocketbox for the host that a program is built for. Use
// github.com/loykin/pocketbox, which loads it.
//
// The library has Linux (GPL-2.0-only) and other programs inside, see README.md.
package native

// Library is compressed with gzip, and empty if there is none for this host. SHA256 is that of the
// library itself, and CoreID that of its build.
var (
	Library []byte
	SHA256  string
	CoreID  string
)
'''
HOST = '''package native

import _ "embed"

//go:embed pocketbox-{host}.gz
var library []byte

func init() {{
	Library = library
	SHA256 = "{sha256}"
	CoreID = "{core_id}"
}}
'''
README = '''# The library of pocketbox for Go

[github.com/loykin/pocketbox](https://github.com/loykin/pocketbox) uses this module. Its files are
built from that repository, and say in `core-*.json` from what.

pocketbox itself is under the MIT licence. The libraries also have Linux (GPL-2.0-only), BusyBox and
other programs of Alpine Linux inside. Their source and licences are in the release
[{guest}](https://github.com/loykin/pocketbox/releases/tag/{guest}), and have to go with programs
that are passed on.
'''


def write(folder, cores):
    """Puts the module into `folder`, with the libraries of these unpacked cores."""
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)

    def text(name, what):
        (folder / name).write_bytes(what.encode())  # Not the line ends of Windows.

    guests = set()
    for core in cores:
        manifest = json.loads((core / "core.json").read_text(encoding="utf-8"))
        host, name = HOSTS[manifest["inputs"]["target"]]
        library = (core / name).read_bytes()
        sha256 = hashlib.sha256(library).hexdigest()
        if sha256 != manifest["artifacts"][name]:
            raise ValueError(f"{core / name} is not that of its manifest")
        guests.add(manifest["inputs"]["guest"]["release"])
        # Without the time, so that the same library makes the same module.
        (folder / f"pocketbox-{host}.gz").write_bytes(gzip.compress(library, 9, mtime=0))
        # Go builds a file with such a name for this host only.
        text(f"native_{host.replace('-', '_')}.go",
             HOST.format(host=host, sha256=sha256, core_id=manifest["core_id"]))
        text(f"core-{host}.json", json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    guest, = guests
    text("go.mod", GO_MOD)
    text("native.go", COMMON)
    text("README.md", README.format(guest=guest))
    for name in ["LICENSE", "THIRD-PARTY.md"]:
        text(name, (ROOT / name).read_text(encoding="utf-8"))


def package(out, module, version, go_mod, files):
    """The three files that the Go command asks for, in `out`. `files` are names and their places."""
    out.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out / f"{version}.zip", "w", zipfile.ZIP_DEFLATED) as archive:
        for name, path in sorted(files):
            # As they are, without the time and the rights of this copy.
            entry = zipfile.ZipInfo(f"{module}@{version}/{name}")
            entry.compress_type = zipfile.ZIP_STORED if name.endswith(".gz") else zipfile.ZIP_DEFLATED
            archive.writestr(entry, path.read_bytes())
    (out / f"{version}.mod").write_bytes(go_mod.encode())
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    (out / f"{version}.info").write_text(json.dumps({"Version": version, "Time": now}))


def native(out, version, folder):
    package(out, MODULE, version, GO_MOD, [(p.name, p) for p in folder.iterdir()])


def consumer(work, released, version):
    """An empty project that gets both modules by name, and the environment for it.

    The Go command finds them in folders, as if they were released. It asks nobody else: what it
    asks of the public proxy for Go modules can stay there for good.
    """
    subprocess.run(["go", "mod", "download", "github.com/ebitengine/purego"], cwd=ROOT, check=True)
    known = Path(subprocess.check_output(["go", "env", "GOMODCACHE"], cwd=ROOT, text=True).strip())
    proxy = work / "proxy"
    shutil.copytree(released, proxy / MODULE / "@v")
    # What a tag has, and not what else is in the folder: a release has its packages there.
    tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT)
    files = {name: ROOT / name for name in tracked.decode().split("\0")
             if name and (ROOT / name).is_file()}
    go_mod = (ROOT / "go.mod").read_text(encoding="utf-8")
    if "-" in version:
        # A trial of the libraries. That go.mod names the version of a release is checked by
        # verify_release.py, and here as nothing else can be found.
        go_mod, count = re.subn(rf"(\t{re.escape(MODULE)}) v\S+", rf"\g<1> {version}", go_mod)
        if count != 1:
            raise ValueError("go.mod does not require the libraries")
    files["go.mod"] = work / "root.mod"
    files["go.mod"].write_bytes(go_mod.encode())
    package(proxy / ROOT_MODULE / "@v", ROOT_MODULE, version, go_mod, files.items())
    env = dict(os.environ, GOWORK="off", GOSUMDB="off", GOFLAGS="-modcacherw", CGO_ENABLED="0",
               GOMODCACHE=str(work / "modules"),
               GOPROXY=f"{proxy.as_uri()},{(known / 'cache/download').as_uri()},off")
    for name in ["GOPRIVATE", "GONOPROXY", "GONOSUMDB"]:
        env[name] = ""
    app = work / "app"
    app.mkdir()
    shutil.copyfile(ROOT / "examples/go/cmd/uppercase/main.go", app / "main.go")
    for command in (["mod", "init", "example.org/consumer"], ["get", f"{ROOT_MODULE}@{version}"],
                    ["mod", "tidy"], ["mod", "verify"]):
        subprocess.run(["go", *command], cwd=app, env=env, check=True)
    for module in [ROOT_MODULE, MODULE]:
        chosen = subprocess.check_output(["go", "list", "-m", module], cwd=app, env=env, text=True)
        if chosen.split() != [module, version]:
            raise ValueError(f"{chosen.strip()} was taken, and not {version}")
    return app, env


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="such as v0.0.1")
    parser.add_argument("out", type=Path)
    parser.add_argument("cores", type=Path, nargs="+", help="pocketbox-core-*.zip of each host")
    args = parser.parse_args()
    if len(args.cores) != len(HOSTS):
        sys.exit("it needs the core of each host")
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        for number, core in enumerate(args.cores):
            with zipfile.ZipFile(core) as archive:
                archive.extractall(work / str(number))
        write(work / "module", [work / str(n) for n in range(len(args.cores))])
        if len(list((work / "module").glob("core-*.json"))) != len(HOSTS):
            sys.exit("two of them are for the same host")
        native(args.out, args.version, work / "module")
        app, env = consumer(work, args.out, args.version)
        for system in ["darwin/arm64", "linux/amd64", "windows/amd64"]:
            env["GOOS"], env["GOARCH"] = system.split("/")
            subprocess.run(["go", "build", "-o", work / "program", "."], cwd=app, env=env, check=True)
        print(f"{MODULE} {args.version} is in {args.out}, and programs for each host build with it")

#!/usr/bin/env python3
"""Writes the notices of everything in the executables: the guest, the Rust crates of the three
systems, and Rust's standard library.

  notices.py --sources DIR --out FILE     DIR is what `sources.sh fetch` made

Without --sources it leaves out the licences of the guest. --target limits it to one system;
--no-std is for a Rust that comes without its notices (rustup's has them).
"""

import argparse
import html.parser
import json
import re
import subprocess
import sys
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TARGETS = ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]
# A crate has to be usable under these alone. Others need a look at what they ask for.
ALLOWED = {
    "0BSD", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause",
    "CDLA-Permissive-2.0", "ISC", "MIT", "Unicode-3.0", "Unlicense", "Zlib",
}
LICENCE_FILE = re.compile(r"^(un)?licen[cs]e|^copying|^copyright|^notice", re.I)
APACHE = ROOT / "third_party/unkernel-rs/LICENSE-APACHE"


def run(*args):
    return subprocess.run(args, cwd=ROOT, check=True, stdout=subprocess.PIPE, encoding="utf-8").stdout


def allowed(expression):
    """Each part joined by AND needs an alternative in ALLOWED; brackets are taken as if around
    alternatives, which can only refuse too much."""
    parts = re.sub(r"[()]", "", expression).replace("/", " OR ").split(" AND ")
    return all(any(a.strip() in ALLOWED for a in part.split(" OR ")) for part in parts)


def crates(targets):
    """The crates linked into the executable: {(name, version): targets}. Those that only run
    while building (build scripts, procedural macros) are not in it."""
    found = {}
    for target in targets:
        tree = run("cargo", "tree", "--locked", "--package", "pocketbox-cli", "--target", target,
                   "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}")
        for line in tree.splitlines():
            name, version = line.split()[:2]
            found.setdefault((name, version[1:]), set()).add(target)
    return found


def licence_files(directory):
    files = [p for p in directory.rglob("*") if LICENCE_FILE.match(p.name) and p.is_file()
             and p.suffix.lower() not in (".rs", ".c", ".h", ".py")]
    return [(str(p.relative_to(directory)), p.read_text("utf-8", "replace")) for p in sorted(files)]


class Text(html.parser.HTMLParser):
    """The text of Rust's notices, which are a web page."""

    BREAKS = {"p", "div", "li", "tr", "h1", "h2", "h3", "h4", "br", "pre", "summary", "details"}

    def __init__(self):
        super().__init__()
        self.out, self.skip = [], 0

    def handle_starttag(self, tag, attrs):
        self.skip += tag in ("style", "script")
        if tag in self.BREAKS:
            self.out.append("\n")

    def handle_endtag(self, tag):
        self.skip -= tag in ("style", "script")
        if tag in self.BREAKS:
            self.out.append("\n")

    def handle_data(self, data):
        if not self.skip:
            self.out.append(data)

    def text(self):
        return re.sub(r"\n\s*\n\s*\n+", "\n\n", "".join(self.out)).strip()


class Notices:
    def __init__(self):
        self.out, self.texts = [], {}

    def line(self, text=""):
        self.out.append(text)

    def heading(self, text):
        self.out += ["", "=" * 78, text, "=" * 78, ""]

    def refer(self, name, text):
        """The number of a text, which is printed once at the end."""
        key = "\n".join(line.rstrip() for line in text.strip().splitlines())
        number, names = self.texts.setdefault(key, (len(self.texts) + 1, []))
        names.append(name)
        return f"[{number}]"


def member(archive, path):
    with tarfile.open(archive) as tar:
        for entry in tar:
            if entry.name.partition("/")[2] == path:
                return tar.extractfile(entry).read().decode("utf-8", "replace")
    sys.exit(f"notices.py: no {path} in {archive}")


def guest(notices, sources):
    rows = [line.split() for line in (ROOT / "scripts/release/guest.txt").read_text().splitlines()
            if line and line[0] != "#"]
    commit = next(r[2] for r in rows if r[:2] == ["git", "unkernel"])
    userspace = next(r[2] for r in rows if r[:2] == ["git", "userspace"])
    notices.heading("The Linux system in the executables")
    notices.line(f"""\
The executables have in them a Linux kernel, which is under the GNU General Public License,
version 2 only, and a small Alpine Linux, parts of which are under that licence too. They come
without any warranty. Their source is in the file pocketbox-sources.tar of the same release;
scripts/release/guest.txt in the source of pocketbox says where each part is from.

- Linux, with the changes and the processor emulator of unkernel
  (https://github.com/pithings/unkernel, commit {commit}):
  GPL-2.0-only, the emulator GPL-2.0-or-later. pocketbox adds calls to its own engine
  (crates/pocketbox-cpu/src/patch.rs).
- BusyBox in the kernel's initramfs: GPL-2.0-only. The init, tools and drivers of unkernel there
  and in the image come from commit {userspace}, except for kwbox
  (including kwtty), which comes from the kernel commit above.
  GPL-2.0-or-later, Copyright (C) 2026 Pooya Parsa. They were compiled with Zig,
  which links musl and its own runtime, and with the header files of Vulkan and libva.
- The packages of the Alpine image, with the licences their recipes state:
""")
    for _, name, version, _, _, *licence in (r for r in rows if r[0] == "apk"):
        notices.line(f"    {name} {version}: {' '.join(licence)}")
    notices.line()
    if not sources:
        notices.line("(Made without the licences of these.)")
        return
    unkernel = next(sources.glob("unkernel-*.tar.gz"))
    texts = [(archive, path) for archive in (unkernel, sources / "userspace.tar.gz")
             for path in ("THIRD-PARTY.md", "LICENSE", "LICENSE-MIT")]
    texts += [(sources / "files" / r[1], r[2]) for r in rows if r[0] == "notice"]
    for file, path in texts:
        name = file.name if path == "-" else f"{file.name}: {path}"
        text = file.read_text("utf-8", "replace") if path == "-" else member(file, path)
        notices.line(f"{name} {notices.refer(name, text)}")


def rust(notices, targets):
    packages = {}
    for target in targets:
        metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1",
                                  "--filter-platform", target))
        packages.update({(p["name"], p["version"]): p for p in metadata["packages"]})
    linked = crates(targets)
    files = {key: licence_files(Path(p["manifest_path"]).parent) for key, p in packages.items()
             if key in linked}
    for key, package in packages.items():
        # Our own, whose licence is at the top.
        if key in linked and not files[key] and not package["source"]:
            files[key] = [("LICENSE", (ROOT / "LICENSE").read_text())]

    notices.heading("Rust crates")
    notices.line("The numbers are those of the texts at the end. A crate is in the executables of all systems\n"
                 "unless some are named.\n")
    problems = []
    for key in sorted(linked):
        package, texts, note = packages[key], files[key], ""
        licence = package["license"] or ""
        if not allowed(licence):
            problems.append(f"{key[0]} {key[1]} is under {licence or 'no stated licence'}")
        if not texts:
            # Of a repository with many crates, not every one has the file.
            texts, note = same_repository(package, packages, files)
        if not texts and "Apache-2.0" in licence:
            texts, note = [("LICENSE-APACHE", APACHE.read_text())], "has no licence file; this is the text of Apache-2.0"
        if not texts:
            problems.append(f"{key[0]} {key[1]} has no licence file")
        notices.line(f"{key[0]} {key[1]}, {licence} {''.join(dict.fromkeys(notices.refer(key[0], t) for _, t in texts))}")
        if package["authors"]:
            notices.line(f"    by {', '.join(package['authors'])}")
        if note:
            notices.line(f"    {note}")
        if package["repository"]:
            notices.line(f"    {package['repository']}")
        if linked[key] != set(targets):
            notices.line(f"    only in {', '.join(sorted(linked[key]))}")
    if problems:
        sys.exit("notices.py: " + "\n            ".join(problems))
    return len(linked)


def same_repository(package, packages, files):
    for key, texts in files.items():
        other = packages[key]
        if texts and package["repository"] and (other["repository"], other["license"]) == \
                (package["repository"], package["license"]):
            return texts, f"the licence file is that of {key[0]}, of the same repository"
    return [], ""


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--sources", type=Path)
    parser.add_argument("--target", action="append")
    parser.add_argument("--no-std", action="store_true")
    args = parser.parse_args()
    notices = Notices()
    notices.line("Notices for the pocketbox executables\n\n"
                 "pocketbox is under the MIT licence. This lists what else is in the executables, by whom, and\n"
                 "under which licence.")
    guest(notices, args.sources)
    count = rust(notices, args.target or TARGETS)
    if not args.no_std:
        docs = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc"
        page = docs / "rust/COPYRIGHT-library.html"
        if not page.exists():  # Homebrew
            page = docs / "rustc/COPYRIGHT-library.html"
        text = Text()
        text.feed(page.read_text("utf-8"))
        notices.heading("The standard library of Rust")
        notices.line(text.text())
    notices.heading("Texts")
    for text, (number, names) in notices.texts.items():
        notices.line(f"[{number}] {', '.join(dict.fromkeys(names))}\n\n{text}\n\n{'-' * 78}\n")
    args.out.write_text("\n".join(notices.out), "utf-8")
    print(f"{args.out}: {count} crates, {len(notices.texts)} texts")


if __name__ == "__main__":
    main()

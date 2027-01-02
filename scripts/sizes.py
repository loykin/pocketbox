"""Report host artifact sizes. Only ordinary CI keeps a baseline across builds."""

import argparse
import json
import os
from pathlib import Path

from core import DIST, library_names


def report(files, baseline, summary, commit):
    previous = {}
    if baseline and baseline.is_file():
        previous = json.loads(baseline.read_text(encoding="utf-8"))
    sizes = {name: path.stat().st_size for name, path in files.items()}
    print("### Distribution sizes\n", file=summary)
    if previous:
        print(f"Compared with cached main at `{previous['commit'][:12]}`.\n", file=summary)
    print("| Artifact | Bytes | MiB | Change (bytes) |\n|---|---:|---:|---:|", file=summary)
    for name, size in sizes.items():
        before = previous.get("sizes", {}).get(name)
        delta = "—" if before is None else f"{size - before:+,}"
        print(f"| {name} | {size:,} | {size / 2**20:.2f} | {delta} |", file=summary)
    print(file=summary)
    if baseline:
        data = {"commit": commit, "sizes": sizes}
        baseline.write_text(json.dumps(data), encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("packages", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    core, = args.packages.glob("pocketbox-core-*.zip")
    wheel, = args.packages.glob("*.whl")
    payload, = (DIST / "go").glob("pocketbox-*.gz")
    files = {"CLI": args.cli, "Shared library": DIST / "lib" / library_names()[0],
             "Core ZIP": core, "Go native payload": payload, "Python wheel": wheel}
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        report(files, args.baseline, summary, os.environ["GITHUB_SHA"])

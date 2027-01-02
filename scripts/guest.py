"""What guest.json says, for the scripts and workflows: the Linux that goes into pocketbox."""

import json
import shlex
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RELEASES = "https://github.com/loykin/pocketbox/releases/download"


def read():
    guest = json.loads((ROOT / "guest.json").read_text(encoding="utf-8"))
    if guest["schema"] != 1:
        raise ValueError("another schema of guest.json")
    return guest


def urls(guest, name):
    """Our release first. It is not there before its tag is pushed; the digest decides anyway."""
    file = {**guest["files"], **guest["base"]}[name]
    return [f"{RELEASES}/{guest['release']}/{name}", *file["also"]]


def shell(guest):
    """Assignments for `eval`."""
    yield "version", guest["version"]
    yield "release", guest["release"]
    for name, file in {**guest["files"], **guest["base"]}.items():
        # unkernel, alpine and base
        short = "base" if name in guest["base"] else name.split(".")[0]
        yield short + "_sha", file["sha256"]
        yield short + "_urls", " ".join(urls(guest, name))


if __name__ == "__main__":
    if sys.argv[1:] != ["shell"]:
        raise SystemExit("usage: guest.py shell")
    # Not the line ends of Windows, which a shell would take for a part of the value.
    lines = (f"{name}={shlex.quote(value)}\n" for name, value in shell(read()))
    sys.stdout.buffer.write("".join(lines).encode())

"""Exercise native programs with Unicode paths, without a shell encoding the arguments."""

import argparse
import subprocess
import tempfile
from pathlib import Path


CASES = {
    "ascii": "test",
    "spaces": "test folder",
    "korean": "\ud55c\uae00 \uacbd\ub85c",
    "japanese": "\u65e5\u672c\u8a9e",
    "chinese": "\u4e2d\u6587",
    "accent": "caf\u00e9",
    "cyrillic": "\u041f\u0440\u0438\u0432\u0435\u0442",
    "emoji": "\U0001f680",
    "combining": "cafe\u0301",
}


def paths(suite):
    for label, name in CASES.items():
        print(f"{suite} path: {label} {ascii(name)}", flush=True)
        # Some filesystems treat the two spellings of cafe as the same name.
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / name
            folder.mkdir()
            yield folder


def check_cli(cli):
    for folder in paths("CLI"):
        packed = folder / (folder.name + ".exe")
        (folder / "note").write_bytes(b"hello\n")
        subprocess.run([cli, "pack", "-o", packed, "--add", "note:/opt/note",
                        "--run", "echo made > /etc/made", "--", "exec", "--",
                        "cat", "/etc/made", "/opt/note"], cwd=folder, check=True, timeout=120)
        if subprocess.check_output([packed], cwd=folder.parent, timeout=60) != b"made\nhello\n":
            raise RuntimeError("Unexpected output from packed executable")
        out = subprocess.check_output([cli, "exec", "-m", f"{folder}:/work:ro", "--",
                                       "cat", "/work/note"], cwd=folder.parent, timeout=60)
        if out != b"hello\n":
            raise RuntimeError("Cannot read the mounted folder")


def check_c(program):
    for folder in paths("C"):
        subprocess.run([program, folder], check=True, timeout=180)
        if not (folder / "copy.qcow2").is_file():
            raise RuntimeError("Missing restored disk")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=["cli", "c"])
    parser.add_argument("program", type=Path)
    args = parser.parse_args()
    (check_cli if args.suite == "cli" else check_c)(args.program.resolve(strict=True))

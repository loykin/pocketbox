"""Attach the guest files to the standalone SMP kernel."""
from pathlib import Path
import sys


def leb(data, pos):
    value = 0
    for shift in range(0, 35, 7):
        byte = data[pos]
        pos += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, pos
    raise ValueError("bad Wasm section size")


def encode(value):
    return bytes([value]) if value < 128 else bytes([128 | (value & 127)]) + encode(value >> 7)


def section(name, data):
    payload = encode(len(name)) + name + data
    return b"\0" + encode(len(payload)) + payload


def with_kwbox(cpio, binary):
    # Keep the release's newc metadata and all other files byte-for-byte.
    pos = 0
    while cpio[pos:pos + 6] == b"070701":
        size = int(cpio[pos + 54:pos + 62], 16)
        namesize = int(cpio[pos + 94:pos + 102], 16)
        name = pos + 110
        start = (name + namesize + 3) & ~3
        end = (start + size + 3) & ~3
        if cpio[name:name + namesize] == b"kw/layer/usr/bin/kwbox\0":
            return (cpio[:pos + 54] + b"%08X" % len(binary) + cpio[pos + 62:start]
                    + binary + bytes(-len(binary) % 4) + cpio[end:])
        pos = end
    raise ValueError("missing kwbox in release initramfs")


def guest_files(data, kwbox):
    sections = {}
    pos = 8
    while pos < len(data):
        length, start = leb(data, pos + 1)
        end = start + length
        if data[pos] == 0:
            size, name = leb(data, start)
            sections[data[name:name + size]] = data[name + size:end]
        pos = end
    # Bring up every CPU before init. Let Linux balance new processes across
    # CPUs so a child can exec while the parent is going to sleep.
    cmd = b"console=hvc0 rdinit=/init kw.smp=boot kw_fork_local=0"
    return (section(b"unkernel.initrd", with_kwbox(sections[b"unkernel.initrd"], kwbox))
            + section(b"unkernel.cmdline", cmd)
            + section(b"unkernel.datadisk", sections[b"unkernel.datadisk"]))


kernel, base, kwbox, out = map(Path, sys.argv[1:])
out.write_bytes(kernel.read_bytes() + guest_files(base.read_bytes(), kwbox.read_bytes()))

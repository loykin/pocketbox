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


def entry(name, mode, data):
    fields = [0, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0]
    head = b"070701" + b"".join(b"%08X" % field for field in fields) + name + b"\0"
    return head + bytes(-len(head) % 4) + data + bytes(-len(data) % 4)


def with_layer(cpio, layer):
    """The release's initramfs with the files below `layer` put into kw/layer, which lies over the
    Linux image. All other files and their newc metadata stay byte-for-byte."""
    new = {b"kw/layer/" + str(path.relative_to(layer)).encode(): path for path in layer.rglob("*")}
    out, there, pos = b"", set(), 0
    while cpio[pos:pos + 6] == b"070701":
        size = int(cpio[pos + 54:pos + 62], 16)
        namesize = int(cpio[pos + 94:pos + 102], 16)
        name = cpio[pos + 110:pos + 110 + namesize - 1]
        end = (((pos + 110 + namesize + 3) & ~3) + size + 3) & ~3
        if name == b"TRAILER!!!":
            break
        there.add(name)
        if name not in new or new[name].is_dir():
            out += cpio[pos:end]
        pos = end
    else:
        raise ValueError("the release initramfs has no end")
    if b"kw/layer/usr/bin/kwbox" not in there:
        raise ValueError("missing kwbox in release initramfs")
    # Sorted, a folder is before what is in it.
    for name, path in sorted(new.items()):
        if path.is_dir():
            if name not in there:
                out += entry(name, 0o40755, b"")
        else:
            out += entry(name, 0o100755, path.read_bytes())
    return out + cpio[pos:]


def guest_files(data, layer):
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
    return (section(b"unkernel.initrd", with_layer(sections[b"unkernel.initrd"], layer))
            + section(b"unkernel.cmdline", cmd)
            + section(b"unkernel.datadisk", sections[b"unkernel.datadisk"]))


kernel, base, layer, out = map(Path, sys.argv[1:])
out.write_bytes(kernel.read_bytes() + guest_files(base.read_bytes(), layer))

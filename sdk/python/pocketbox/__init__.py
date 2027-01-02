"""Embed Linux in Python using the pocketbox C library."""

from __future__ import annotations

import ctypes as c
import os
import subprocess
from dataclasses import dataclass
from threading import Lock
from weakref import finalize

from ._native import call, lib

__all__ = ["Machine", "Folder", "create", "core_id", "guest", "abi_version"]
__version__ = lib.pocketbox_version().decode()
core_id = lib.pocketbox_core_id().decode()
# The release of the Linux inside, which has its source and licences.
guest = lib.pocketbox_guest().decode()
abi_version = lib.pocketbox_abi_version()


def _text(value):
    if not isinstance(value, str) or "\0" in value:
        raise ValueError("expected a string without NUL")
    return value.encode()


def _number(value, bits, minimum=1):
    if type(value) is not int or not minimum <= value < 2**bits:
        raise ValueError(f"expected an integer between {minimum} and {2**bits - 1}")
    return value


@dataclass(frozen=True)
class Folder:
    """Share a host directory at a guest path. Writes require read_only=False."""

    host: os.PathLike[str] | str
    guest: str
    read_only: bool = True


def create(file, *, size=0):
    """Create a new persistent box. Size is in bytes, with 0 for the default."""
    options = lib.pocketbox_open(_text(os.fspath(file)))
    try:
        call(lib.pocketbox_create, options, _number(size, 64, 0))
    finally:
        lib.pocketbox_options_free(options)


class Machine:
    """A disposable VM or an opened box. Use with a context manager or close()."""

    def __init__(self, file=None, *, temporary=False, memory=None, cpus=None,
                 allow_hosts=(), share=(), publish=()):
        """Start Linux. Memory is in MiB. A temporary box discards writes."""
        self._lock = Lock()
        if isinstance(allow_hosts, (str, bytes)):
            raise TypeError("allow_hosts must be a sequence of hostnames")
        options = lib.pocketbox_plain() if file is None else lib.pocketbox_open(_text(os.fspath(file)))
        try:
            if temporary:
                lib.pocketbox_set_temporary(options)
            if memory is not None:
                lib.pocketbox_set_memory(options, _number(memory, 32))
            if cpus is not None:
                lib.pocketbox_set_cpus(options, _number(cpus, 32))
            for host in allow_hosts:
                lib.pocketbox_allow_host(options, _text(host))
            for folder in share:
                if not isinstance(folder, Folder) or type(folder.read_only) is not bool:
                    raise TypeError("expected a Folder with a boolean read_only flag")
                lib.pocketbox_share(options, _text(os.fspath(folder.host)),
                                    _text(folder.guest), folder.read_only)
            for port in publish:
                lib.pocketbox_publish(options, _number(port, 16))
            self._vm = call(lib.pocketbox_start, options)
            self._free = finalize(self, lib.pocketbox_machine_free, self._vm)
        finally:
            lib.pocketbox_options_free(options)

    def _handle(self):
        if not self._free.alive:
            raise RuntimeError("machine closed")
        return self._vm

    def __enter__(self):
        self._handle()
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        """Wait for the current command, stop the VM and release its resources."""
        with self._lock:
            if self._free.alive:
                try:
                    call(lib.pocketbox_stop, self._vm)
                finally:
                    self._free()

    def port(self, guest_port):
        """Return the local port for a published guest port."""
        with self._lock:
            return call(lib.pocketbox_port, self._handle(), _number(guest_port, 16))

    def run(self, args, *, input=b"", timeout_ms=30000, check=False,
            cwd=None, env=None, user=None):
        """Run an argument list and return a CompletedProcess with byte streams."""
        if not isinstance(args, (list, tuple)) or not args or not args[0]:
            raise ValueError("expected a nonempty argument list")
        if not isinstance(input, bytes):
            raise TypeError("input must be bytes")
        argv = (c.c_char_p * (len(args) + 1))(*map(_text, args), None)
        with self._lock:
            vm = self._handle()
            cmd = lib.pocketbox_command_new(argv)
            try:
                if cwd is not None:
                    lib.pocketbox_command_folder(cmd, _text(cwd))
                if user is not None:
                    lib.pocketbox_command_user(cmd, _text(user))
                if env is not None:
                    for name, value in env.items():
                        lib.pocketbox_command_env(cmd, _text(name), _text(value))
                lib.pocketbox_command_input(cmd, input, len(input))
                lib.pocketbox_command_timeout(cmd, _number(timeout_ms, 64))
                output = call(lib.pocketbox_run, vm, cmd)
                try:
                    r = output.contents
                    result = subprocess.CompletedProcess(
                        args, r.code, c.string_at(r.out, r.out_size), c.string_at(r.err, r.err_size)
                    )
                finally:
                    lib.pocketbox_output_free(output)
            finally:
                lib.pocketbox_command_free(cmd)
        if check:
            result.check_returncode()
        return result

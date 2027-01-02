"""ctypes declarations for crates/pocketbox-c/include/pocketbox.h."""

import ctypes as c
import json
from pathlib import Path


class Output(c.Structure):
    _fields_ = [
        ("code", c.c_int32),
        ("out", c.c_void_p),
        ("out_size", c.c_size_t),
        ("err", c.c_void_p),
        ("err_size", c.c_size_t),
    ]


def _load():
    folder = Path(__file__).resolve().parent
    paths = [folder / name for name in ("libpocketbox_c.dylib", "libpocketbox_c.so", "pocketbox_c.dll")]
    path = next((p for p in paths if p.is_file()), None)
    if path is None:
        raise ImportError("Install the pocketbox wheel for this platform")
    lib = c.CDLL(str(path))
    ptr, text, error = c.c_void_p, c.c_char_p, c.POINTER(c.c_void_p)
    for name, result, *args in [
        ("version", text),
        ("core_id", text),
        ("guest", text),
        ("abi_version", c.c_uint32),
        ("carries_linux", c.c_bool),
        ("plain", ptr),
        ("open", ptr, text),
        ("set_memory", None, ptr, c.c_uint32),
        ("set_cpus", None, ptr, c.c_uint32),
        ("set_temporary", None, ptr),
        ("allow_host", None, ptr, text),
        ("share", None, ptr, text, text, c.c_bool),
        ("publish", None, ptr, c.c_uint16),
        ("create", c.c_bool, ptr, c.c_uint64, error),
        ("start", ptr, ptr, error),
        ("options_free", None, ptr),
        ("port", c.c_int32, ptr, c.c_uint16, error),
        ("stop", c.c_bool, ptr, error),
        ("machine_free", None, ptr),
        ("command_new", ptr, c.POINTER(text)),
        ("command_input", None, ptr, text, c.c_size_t),
        ("command_timeout", None, ptr, c.c_uint64),
        ("command_folder", None, ptr, text),
        ("command_user", None, ptr, text),
        ("command_env", None, ptr, text, text),
        ("command_free", None, ptr),
        ("run", c.POINTER(Output), ptr, ptr, error),
        ("output_free", None, ptr),
        ("string_free", None, ptr),
    ]:
        fn = getattr(lib, "pocketbox_" + name)
        fn.restype, fn.argtypes = result, args
    manifest = json.loads((folder / "core.json").read_text())
    if (lib.pocketbox_abi_version() != 1 or manifest["inputs"]["abi"] != 1
            or lib.pocketbox_version().decode() != manifest["inputs"]["version"]
            or lib.pocketbox_core_id().decode() != manifest["core_id"]):
        raise ImportError("The native core does not match this pocketbox package")
    if not lib.pocketbox_carries_linux():
        raise ImportError("The pocketbox library was built without its Linux guest")
    return lib


lib = _load()


def call(function, *args):
    error = c.c_void_p()
    result = function(*args, c.byref(error))
    if error.value:
        try:
            raise RuntimeError(c.string_at(error).decode(errors="replace"))
        finally:
            lib.pocketbox_string_free(error)
    if not result or result == -1:
        raise RuntimeError("pocketbox call failed")
    return result

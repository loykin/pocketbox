"""What Python needs to call the library: scripts/test-c.sh runs it with the path of the library."""

import ctypes
import sys


class Output(ctypes.Structure):
    _fields_ = [
        ("code", ctypes.c_int32),
        ("out", ctypes.POINTER(ctypes.c_char)),
        ("out_size", ctypes.c_size_t),
        ("err", ctypes.POINTER(ctypes.c_char)),
        ("err_size", ctypes.c_size_t),
    ]


box = ctypes.CDLL(sys.argv[1])
pointer = ctypes.c_void_p
for name, result, *arguments in [
    ("plain", pointer),
    ("start", pointer, pointer, pointer),
    ("command_new", pointer, pointer),
    ("run", ctypes.POINTER(Output), pointer, pointer, pointer),
    ("output_free", None, pointer),
    ("command_free", None, pointer),
    ("machine_free", None, pointer),
    ("options_free", None, pointer),
]:
    function = getattr(box, "pocketbox_" + name)
    function.restype, function.argtypes = result, arguments

error = ctypes.c_char_p()
options = box.pocketbox_plain()
machine = box.pocketbox_start(options, ctypes.byref(error))
assert machine, error.value
command = box.pocketbox_command_new((ctypes.c_char_p * 3)(b"echo", b"hello", None))
output = box.pocketbox_run(machine, command, ctypes.byref(error))
assert output, error.value
said = output[0]
assert (said.code, said.out[: said.out_size]) == (0, b"hello\n")
box.pocketbox_output_free(output)
box.pocketbox_command_free(command)
box.pocketbox_machine_free(machine)
box.pocketbox_options_free(options)
print("the library works in Python")

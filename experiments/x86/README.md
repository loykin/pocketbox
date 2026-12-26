# x86-64 Linux without a hypervisor

An experiment, not part of the product: x86-64 programs in the guest run on an x86-64 processor through our own engine (`crates/pocketbox-cpu/src/x86.rs`). It needs neither KVM nor the Windows Hypervisor Platform, no administrator, and works the same on Linux and Windows. The processor has to have AVX2.

- `kernel.sh` builds the kernel: unkernel with x86-64 tasks, which is [a draft there](https://github.com/pithings/unkernel/pull/100), and `kernel.patch` (GPL-2.0-only), which lets the host run them.
- `image.sh` makes an Alpine Linux for x86-64 with a C++ compiler and the tests in `guest/`, and the same one for arm64.
- `compare.sh` measures the same work in an arm64 Linux, as pocketbox has it now, and in this one.
- `test.sh` runs the tests. The workflow `x86.yml` does all of this on Linux and on Windows.

Neither the kernel nor the image belongs in the repository. `POCKETBOX_X86=emulator` turns the engine off, to compare.

Not done: pause and resume, more than one VM in a process, and 32-bit programs, which stay in the emulator.

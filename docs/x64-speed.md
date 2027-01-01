# Speed on x64: what was tried

Read this before trying to make boxes faster on x64 hosts. As of December 2026 nothing below is in the product, and the box stays an arm64 Linux on every host.

## Where the time goes

On x64 our engine translates the guest's arm64 code. The processor's own address translation cannot be used for that, so the engine does it in software: about 8 instructions for every load and store. That is 32 to 44% of the time in the four workloads measured, and it is spread over all code: there is no hot spot to fix. Emulators without a hypervisor have this in common; [QEMU was measured](https://research.ibm.com/publications/optimizing-memory-translation-emulation-in-full-system-emulators) at 38% for its memory emulation.

## Results

Seconds on one server (Xeon Cascade Lake, itself a virtual machine as it seems), the median of 3. The KVM column is from an earlier run of an experiment on that server.

| Work | arm64 box, as it is | x86-64 box, JIT | x86-64 box, KVM | no VM |
|---|---:|---:|---:|---:|
| shell loop, 1,000,000 rounds | 11.26 | 12.31 | 2.3 | 2.12 |
| gzip and back, 40 MB | 2.71 | 2.70 | not measured | 0.38 |
| 1,500 processes | 1.72 | 2.04 | 3.2 | 0.92 |

On a Windows runner of the CI the x86-64 JIT was as fast as the arm64 one in the shell loop, and slower in the rest: 17% for gzip, 32% for compiling C++, 60% for processes.

## Starting on Windows is uneven, and it is not understood

Two Windows hosts, both 11 build 26300 with Defender's real-time scanning on, do not agree on how long a box takes to be ready. The first is an embedder's, measured with `exec --json` and `timings.ready_ms`, the same command one after another on an idle machine; the second is a laptop where whole `exec` runs were timed, boot and all.

| Host | Virtualization-based security | Time to a command that does nothing |
|---|---|---:|
| Embedder's | running | 3,477 · 6,757 · 14,522 · 22,544 ms |
| Core Ultra 7 155H laptop | enabled, not running (no Secure Boot in its firmware) | about 1,000 ms, every run, and capped at the time |

On the first, two of about 25 boots never reached readiness and gave up after 69 s, which is the two 30 s gates in `host.rs` and the module load between them. On the second none failed.

Suspected, and not shown: the engine writes its code into pages it takes `PAGE_EXECUTE_READWRITE` (`x64.rs`), and one boot compiles about 8,400 blocks into 3.6 MB of them. Where VBS runs, the host's own kernel is under a hypervisor and every change to a page's permissions goes through its second level of translation, which costs more and varies more than on a host without it. That would fit both the size of the gap and its unevenness, and the slow host's worst boot (22.5 s) is near what the fast one takes with our engine turned off (22 s), as if the translation were being paid for twice.

The scanner is the other half of the guess, and this much of it was measured. On the laptop, writing 400 files of 16 KiB took 3,555 ms in a folder Defender watches and 1,084 ms in one it had been told to leave alone: 3.3 times, with the caches warm. What that lands on here is the cache, where the first boot of a version writes 33 MB of compiled kernel, and a build, which wrote some fourteen thousand files. That build took 57 minutes on that laptop, with the folder watched and the machine capped. None of it was measured against readiness itself, so it is a cost of the right shape and not an account of the gap.

What would settle either is one host measured with that suspect turned on and off in turn. For the scanner a folder can be excluded, as above. For VBS nobody has done it: the laptop cannot run VBS without Secure Boot, which is a firmware setting.

## The laptop was capped by a setting

Windows keeps a power mode overlay beside the scheme, at `HKLM\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes` under `ActiveOverlayAcPowerScheme` and its DC twin. It was not at `Best performance`. The scheme's own `PROCTHROTTLEMAX` reads 100% either way, so `powercfg /q <scheme> SUB_PROCESSOR` does not show it, and `powercfg /overlaylist` is refused on build 26300.

Set right, and measured on it:

| | |
|---|---:|
| A dependency chain, one thread | 771 million steps a second |
| The same, all 22 threads | 10,910 million |
| The same, after 90 s of it | 9,817 million |
| The whole workspace from nothing, release | 3 m 07 s |

The readiness figures above were taken before that.

## What was tried

**An x86-64 box on a JIT: dropped.** The guest's instructions can stay nearly as they are, but not its memory accesses, and those are what costs. It is correct on Linux and Windows, and no faster. It is on the branch `x86-jit`, with its tests in `experiments/x86`.

**An x86-64 box on KVM: only when somebody needs it.** Computing is about 5 times as fast. Starting processes is slower than now, because each stay in the VM cost about 25 µs there; a server that is not a virtual machine itself may do better. What speaks against it:

- KVM only runs guests of the host's own kind, so there would be two kinds of boxes, and the x86-64 one would be slow on a Mac.
- It needs access to `/dev/kvm`, and on Windows the same work again for the Windows Hypervisor Platform.
- It needs a second kernel. unkernel's x86-64 support, [merged since](#x86-64-programs-without-qemu), is for programs in its emulator, not for KVM.

The experiment is on the branch `x86-jit`, in `experiments/x86/kvm`. It is worth another look when unkernel runs x86-64 on the processor itself, and somebody has long computations on x64 servers and no need to move the box to a Mac.

**Mapping the guest's pages into our process, for arm64 boxes: not built.** The host's processor would then translate the addresses, as in [ESPT](https://experts.umn.edu/en/publications/efficient-memory-virtualization-for-cross-isa-system-mode-emulati/) (1.51 times as fast for arm on x64). The gain was estimated first, by doing the present check and the one that would remain once more for each access, and taking the time that adds as its cost:

| Work | with the mapping | without any check |
|---|---:|---:|
| shell loop | 1.27x | 1.61x |
| awk | 1.22x | 1.48x |
| sort | 1.32x | 1.78x |
| gzip | 1.27x | 1.60x |

A check has to remain, or the guest could reach our own memory. The mapping itself is not in these numbers: about 9 µs a page, which would double the time of the 1,500 processes, so that it could only be for programs that run long. It also needs a kernel with 39-bit user addresses instead of 48-bit ones, handlers for faults on Linux and on Windows, and a new look at the isolation. The goal set before was 1.3x for the shell loop.

**Checking neighbouring accesses together: dropped.** About 400 lines for 4% in the shell loop.

## Not tried

- One check for all accesses near the same address, on top of the mapping. It is the one idea left that could bring the mapping well above 1.3x.
- Running x86-64 programs directly and catching only their system calls, as gVisor does with [Systrap](https://gvisor.dev/blog/2023/04/28/systrap-release/). That needs seccomp, so Linux, and an x86-64 box.

x86-64 *programs* are another matter: they run in the arm64 box, see [examples](../examples/README.md#programs-for-x86-64).

## x86-64 programs without QEMU

unkernel merged [x86-64 and i386 programs beside arm64](https://github.com/pithings/unkernel/pull/100) on 28 December 2026: the kernel starts them itself, and its emulator translates them to WebAssembly, which Cranelift compiles. pocketbox had QEMU for them before, and does it this way since the kernel at `688b42a` (Linux 7.4), which has the first improvements of that translator too. Our engine runs the arm64 tasks as before and the library's JIT the x86-64 ones, in the same box. It took new places in `patch.rs` and one condition in `host.rs`.

Seconds on an Apple silicon Mac that was in use, the best of 2 or 3, of one for QEMU on our JIT. The programs are those in `experiments/x86-programs` on the branch `x86-kernel`, with more rounds than the scripts there have now.

| x86-64 program | New kernel | QEMU, hypervisor | QEMU, our JIT | arm64 program, hypervisor |
|---|---:|---:|---:|---:|
| calls, `fib(37)` | 0.52 | 0.24 | 0.96 | 0.03 |
| random memory, 60 M | 2.81 | 2.62 | 12.19 | 0.32 |
| floating point | 1.80 | 4.84 | 20.27 | 0.05 |
| gzip and back, 60 MB | 1.73 | 1.42 | 4.61 | 0.59 |
| 300 processes | 0.19 | 2.04 | 13.08 | 0.15 |
| shell loop, 200,000 rounds | 11.16 | 2.46 | 14.15 | 0.21 |
| Python that says hi | 0.86 | 0.21 | 3.99 | 0.02 |
| Python, `fib(30)` | 3.54 | 1.08 | not measured | not measured |

- Against QEMU on our JIT it was faster in all that was measured. Against QEMU on the hypervisor it is faster for processes and floating point, about the same for gzip and memory, and 2 to 5 times slower for calls, the shell loop and Python.
- arm64 programs took the same time as with the old kernel.
- The root of an x86-64 container image works with `chroot`: Python with OpenSSL, SQLite, threads and processes. With QEMU as we install it, it does not start there.
- The released Alpine image would still hand x86-64 programs to QEMU. `scripts/kernel/x86.sh` puts newer files of unkernel over it.

On x64 hosts, in the CI of the branch `x86-kernel` ([run](https://github.com/loykin/pocketbox/actions/runs/53085940580)): seconds, the better of 2, with 2 processors in the box. The two hosts are different machines of GitHub, so only compare within one. QEMU ran in the released v0.0.1-dev.2, on our JIT as all does there.

| x86-64 program | Linux: new kernel | QEMU | arm64 program | Windows: new kernel | QEMU | arm64 program |
|---|---:|---:|---:|---:|---:|---:|
| calls, `fib(34)` | 0.49 | 0.56 | 0.05 | 0.34 | 0.27 | 0.03 |
| random memory, 10 M | 0.94 | 3.38 | 0.38 | 0.57 | 1.80 | 0.24 |
| floating point | 1.82 | 5.08 | 0.07 | 1.55 | 2.75 | 0.04 |
| gzip and back, 16 MB | 1.29 | 4.98 | 0.62 | 0.79 | 2.28 | 0.44 |
| 100 processes | 0.09 | 6.25 | 0.06 | 0.05 | 3.86 | 0.03 |
| shell loop, 50,000 rounds | 8.98 | 7.97 | 0.44 | 6.07 | 4.34 | 0.27 |
| Python that says hi | 3.44 | 9.29 | 0.19 | 2.22 | 5.98 | 0.12 |
| Python, `fib(25)` | 2.77 | 7.68 | 0.23 | 1.80 | 4.80 | 0.12 |
| Python that loads OpenSSL, SQLite and others | 16.13 | 21.77 | 1.05 | 10.73 | 14.16 | 0.61 |

- It was faster than QEMU in 8 of 9 on Linux and 7 of 9 on Windows, mostly 2 to 4 times, and far more for processes. The shell loop was slower on both, calls on Windows.
- It is still about 2 to 40 times slower than the same program for arm64, but for starting processes. Python needs seconds to start: most of that is probably translating code that runs once, which was not looked into.
- arm64 programs took about the same time with both kernels here too.

Not known: why the shell loop is slow, and large programs other than Python.

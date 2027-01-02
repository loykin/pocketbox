# Source of what is in the pocketbox executables

It goes with the executables, or the kernel (`unkernel.wasm`) and the Alpine image (`alpine.erofs`), of the same release. `guest.txt` lists every part with its digest or commit, its place on the web, and for the packages the licence.

- `files/linux-7.4.tar.xz`: Linux as kernel.org has it.
- `unkernel-*.tar.gz`: the checkout for the kernel, kwbox and the files for x86 programs. It has the changes to Linux (`kernel/patches/linux`, applied in the order of `series`), among them the kernel's configuration (`arch/wasm/configs/kw_defconfig` and `kw_smp.config`, in `wasm-add-kw_defconfig.patch`); the processor emulator that is linked into the kernel (`src`); and the scripts that build all of it.
- `userspace.tar.gz` holds the earlier unkernel checkout that built the initramfs, its first init, the other tools and drivers (`guest`, `gl/bridge`, `vk/icd`, `va`), the disk template and the Alpine layer.
- `aports/`: the recipes, with patches and configuration, of the packages in the Alpine image, each at the commit the package was built from. `busybox.tar.gz` is also that of the busybox in the kernel's initramfs.
- `files/`: what these recipes download, and some licences.
- `pocketbox.tar.gz`: pocketbox itself. It changes the kernel once more when the executable is built: `crates/pocketbox-cpu/src/patch.rs` adds calls to pocketbox's engine to unkernel's WebAssembly file, which `scripts/pack.sh` then has compiled for the processor.

Not here are the programs that build it: Zig 0.16.0, clang 22, Binaryen 134.a, and LLVM 22.1.8 for the linker, whose changes are in `kernel/patches/llvm` of unkernel. unkernel's scripts name them and download the last two, and also the header files of libva and Vulkan.

## Building it

Run `scripts/kernel.sh --build` in the pocketbox source tree to reproduce the SMP bundle. The script uses a temporary Linux container, builds the patched WebAssembly driver of lld against LLVM 22.1.8, and runs unkernel's SMP build on the Linux tarball. The build sets the kernel version stamp to the short unkernel commit and the timestamp to its commit date. The kernel command line includes `kw.smp=boot` so that the first command sees all CPUs. With `kw_fork_local=0`, Linux uses its standard fork placement.

`scripts/kernel/bundle.py` takes the initramfs and the disk template from the verified release of unkernel that `guest.json` names as `unkernel-base.wasm`. It replaces only `kw/layer/usr/bin/kwbox` in the initramfs with the executable built by `scripts/kernel/kwbox.sh` using the kernel checkout, and adds the files of `scripts/kernel/x86.sh` from there to `kw/layer`. To build the original release files from source, use the checkout in `userspace.tar.gz` on Linux and run `./setup.sh` (see its `kernel/README.md`). The Alpine image comes from the same release.

`scripts/pack.sh` checks the bundle and the Alpine image against `guest.json`. A different kernel requires checking the hook locations in `crates/pocketbox-cpu/src/patch.rs` and changing the pins.

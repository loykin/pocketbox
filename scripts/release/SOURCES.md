# Source of what is in the pocketbox executables

It goes with the executables of the same release. `guest.txt` lists every part with its digest or commit, its place on the web, and for the packages the licence.

- `files/linux-7.3.4.tar.xz`: Linux as kernel.org has it.
- `unkernel-*.tar.gz`: the repository unkernel's release was built from. It has the changes to Linux (`kernel/patches/linux`, applied in the order of `series`), among them the kernel's configuration (`arch/wasm/configs/kw_defconfig` and `kw_smp.config`, in `wasm-add-kw_defconfig.patch`); the processor emulator that is linked into the kernel (`src`); the guest's first init, tools and drivers (`guest`, `gl/bridge`, `vk/icd`, `va`); and the scripts that build all of it.
- `aports/`: the recipes, with patches and configuration, of the packages in the Alpine image, each at the commit the package was built from. `busybox.tar.gz` is also that of the busybox in the kernel's initramfs.
- `files/`: what these recipes download, and some licences.
- `pocketbox.tar.gz`: pocketbox itself. It changes the kernel once more when the executable is built: `crates/pocketbox-cpu/src/patch.rs` adds calls to pocketbox's engine to unkernel's WebAssembly file, which `scripts/pack.sh` then has compiled for the processor.

Not here are the programs that build it: Zig 0.16.0, clang 22, Binaryen 133, and LLVM 22.1.8 for the linker, whose changes are in `kernel/patches/llvm` of unkernel. unkernel's scripts name them and download the last two, and also the header files of libva and Vulkan.

## Building it

In a checkout of unkernel at the commit in `guest.txt`, on Linux: `./setup.sh`, then `kernel/build.sh smp` if that did not make the SMP kernel (see `kernel/README.md` there). The scripts get Linux from kernel.org's git; the archive here is the same version. `uname -v` in the guest begins with a number that unkernel computes from the kernel's source and the emulator's, so that a build from the same source shows the same one.

pocketbox takes only files with the digests in `third_party/unkernel-rs/src/cache.rs`, and `patch.rs` fits one build of the kernel: to run a changed kernel, both have to be changed too.

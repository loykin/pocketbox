#!/bin/bash
# Run inside the disposable Linux builder. Only the bundle goes to stdout.
set -euo pipefail
exec 3>&1 >&2
export PATH=/usr/lib/llvm-22/bin:$PATH DEBIAN_FRONTEND=noninteractive
# Keep the compiler build string (part of linux_banner) and the lld ABI
# stable. The archived Debian index is signed, but its freshness date expires.
sed -i '/^URIs:/cURIs: http://snapshot.debian.org/archive/debian/20261226T090000Z/\nCheck-Valid-Until: no' /etc/apt/sources.list.d/debian.sources
apt-get update -qq -o APT::Update::Error-Mode=any
apt-get install -y -qq --no-install-recommends clang-22 llvm-22-dev liblld-22-dev lld-22 \
    flex bison bc m4 patch git make gcc g++ python3 curl ca-certificates xz-utils zlib1g-dev libzstd-dev
clang --version | grep -F '22.1.8 (4+b1)'
mkdir /work
cd /work
tar xzf /inputs/unkernel.tar.gz --strip-components=1
tar xzf /inputs/llvm.tar.gz --strip-components=1 --wildcards '*/lld/wasm/*'

# Only the WebAssembly driver needs unkernel's patches. Link it to Debian's
# matching LLVM and lldCommon instead of building all of LLVM.
for p in kernel/patches/llvm/*.patch; do git apply "$p"; done
mkdir -p vendor/toolchain/bin
for t in clang llvm-ar llvm-nm llvm-objcopy llvm-objdump llvm-ranlib llvm-readelf llvm-strip; do
    ln -s /usr/lib/llvm-22/bin/$t vendor/toolchain/bin/$t
done
cd lld/wasm
echo '#define LLD_VERSION_STRING "22.1.8"' > /usr/lib/llvm-22/include/lld/Common/Version.inc
llvm-tblgen -I /usr/lib/llvm-22/include Options.td -gen-opt-parser-defs -o Options.inc
cat >main.cpp <<'CPP'
#include "lld/Common/Driver.h"
#include "llvm/Support/raw_ostream.h"
LLD_HAS_DRIVER(wasm)
int main(int argc, const char **argv) {
    return lld::lldMain({argv, (size_t)argc}, llvm::outs(), llvm::errs(),
                        {{lld::Wasm, &lld::wasm::link}}).retCode;
}
CPP
read -r -a flags <<<"$(llvm-config --cxxflags)"
printf '%s\n' ./*.cpp | xargs -P 5 -n1 clang++ "${flags[@]}" -O1 -DNDEBUG -c
clang++ ./*.o -L/usr/lib/llvm-22/lib -llldCommon -lLLVM-22 -o /work/vendor/toolchain/bin/wasm-ld
cd /work
cat kernel/patches/llvm/*.patch | sha256sum | cut -d' ' -f1 >vendor/toolchain/bin/.llvm-patches
mkdir -p vendor/toolchain/{zig,binaryen} vendor/src/linux-wasm-kernel
tar xf /inputs/zig.tar.xz -C vendor/toolchain/zig --strip-components=1
tar xf /inputs/binaryen.tar.gz -C vendor/toolchain/binaryen --strip-components=1

# Use the verified kernel.org archive. Only the git id used to apply the
# upstream patch series differs from a shallow clone.
cd vendor/src/linux-wasm-kernel
tar xf /inputs/linux.tar.xz --strip-components=1
git init -q
git config user.name unkernel
git config user.email unkernel@localhost
git -c core.compression=0 add -f .
git -c gc.auto=0 commit -qm base
base=$(git rev-parse HEAD)
cd /work
sed "s/^LINUX_BASE=.*/LINUX_BASE=$base/" kernel/build.sh >kernel/from-tar.sh
export KBUILD_BUILD_VERSION=688b42a KBUILD_BUILD_TIMESTAMP="Tue Dec 29 00:00:00 UTC 2026"
bash kernel/from-tar.sh smp
bash /build/kwbox.sh
bash /build/x86.sh
python3 /build/bundle.py vendor/build/kernel-smp/vmlinux32.wasm /inputs/base.wasm \
    vendor/build/initramfs/base/kw/layer /work/bundle.wasm
cat /work/bundle.wasm >&3

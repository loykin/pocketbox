#!/usr/bin/env bash
# kernel.sh DIR: builds in DIR unkernel's Linux with x86-64 tasks, and with kernel.patch, which
# lets the host run them. Leaves DIR/vendor/build/bundle/unkernel.wasm. Needs clang 22 and what
# DIR/setup.sh --check asks for.
set -euo pipefail

# https://github.com/pithings/unkernel/pull/100, not in a release yet
COMMIT=09fd645d9a10afe87959ec5db07e6f04ccc18aac
REPO=${UNKERNEL_REPO:-https://github.com/pithings/unkernel.git}

here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
cd "$1"
[ -d .git ] || git init -q
git fetch -q --depth 1 "$REPO" "$COMMIT"
git -c advice.detachedHead=false checkout -q --force "$COMMIT"

# Alpine keeps only the newest build of a package: this one took the place of the pinned one.
sed -i -e 's/busybox-static-1.37.0-r32/busybox-static-1.37.0-r35/' \
	-e 's/677be92640c267bb276d96701dbda9c771fcfea7a08a8b7b43d3b2c67e520834/dccb891593802ade9f50584c5f88f1e7f3899e34bb13b4c5d9c56ee37441b0f8/' \
	guest/base/pins.sh

cp "$here/kernel.patch" kernel/patches/linux/pocketbox-x86.patch
echo pocketbox-x86.patch >> kernel/patches/linux/series

# Without the drivers for the guest's graphics and video
export KW_VK=0 KW_VA=0
kernel/build.sh kernel
kernel/build.sh smp
KW_SMP=1 kernel/build.sh base
ls -l vendor/build/bundle/unkernel.wasm

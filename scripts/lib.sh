#!/bin/sh
# Builds target/dist/lib, the library for C and what can call it, with the kernel and the Linux
# image inside: the header, a shared library, and one to link into a program.
#
# As for the executable: whoever gives them to others has to offer the source of the kernel.
set -eu
cd "$(dirname "$0")/.."
out=target/dist/lib
exe=
case $(uname) in
MINGW* | MSYS*)
	exe=.exe
	export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
	;;
esac
mkdir -p "$out"

# What scripts/pack.sh made is good, unless it is for another kernel or runtime.
kernel=target/embed/kernel.cwasm
if [ ! -f $kernel ] || [ Cargo.lock -nt $kernel ] || [ third_party/unkernel-rs/src/cache.rs -nt $kernel ]; then
	export POCKETBOX_CACHE_DIR="${POCKETBOX_CACHE_DIR:-$PWD/target/guest}"
	scripts/kernel.sh
	POCKETBOX_EMBED="" cargo build --release
	"target/release/pocketbox$exe" embed-files ${OFFLINE:+--offline} target/embed
fi
POCKETBOX_EMBED="$PWD/target/embed" cargo build --release --package pocketbox-c

cp crates/pocketbox-c/include/pocketbox.h "$out"
for file in libpocketbox_c.a libpocketbox_c.dylib libpocketbox_c.so pocketbox_c.lib \
	pocketbox_c.dll pocketbox_c.dll.lib; do
	[ ! -f "target/release/$file" ] || cp "target/release/$file" "$out"
done
ls -l "$out"

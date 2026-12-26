#!/bin/sh
# Builds target/dist/pocketbox, one file with the kernel and the Linux image inside.
# Build the kernel and fetch the image once. OFFLINE=1 requires both in the cache.
#
# The kernel inside is GPL-2.0-only: whoever gives the file to others has to offer its source.
set -eu
cd "$(dirname "$0")/.."
out=target/dist
exe=
case $(uname) in
MINGW* | MSYS*)
	exe=.exe
	# Without it the file needs the Visual C++ runtime, which not every Windows has.
	export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
	;;
esac
mkdir -p "$out"

export POCKETBOX_CACHE_DIR="${POCKETBOX_CACHE_DIR:-$PWD/target/guest}"
scripts/kernel.sh
POCKETBOX_EMBED="" cargo build --release
"target/release/pocketbox$exe" embed-files ${OFFLINE:+--offline} target/embed
POCKETBOX_EMBED="$PWD/target/embed" cargo build --release

cp "target/release/pocketbox$exe" "$out/pocketbox.new$exe"
if [ "$(uname)" = Darwin ]; then
	# Without the entitlement it still runs, without the hypervisor. SIGN names an identity.
	codesign --force --sign "${SIGN:--}" --entitlements scripts/pocketbox.entitlements "$out/pocketbox.new$exe"
fi
mv "$out/pocketbox.new$exe" "$out/pocketbox$exe"
ls -l "$out/pocketbox$exe"

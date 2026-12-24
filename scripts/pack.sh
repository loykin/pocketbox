#!/bin/sh
# Builds target/dist/pocketbox, one file with the kernel and the Linux image inside.
# The pinned files are downloaded once unless they are in the cache; OFFLINE=1 forbids that.
#
# The kernel inside is GPL-2.0-only: whoever gives the file to others has to offer its source.
set -eu
cd "$(dirname "$0")/.."
out=target/dist
exe=
case $(uname) in MINGW* | MSYS*) exe=.exe ;; esac
mkdir -p "$out"

# The kernel is compiled for our engine, which is not yet the default everywhere.
export POCKETBOX_JIT=1

POCKETBOX_EMBED= cargo build --release
"target/release/pocketbox$exe" embed-files ${OFFLINE:+--offline} target/embed
POCKETBOX_EMBED="$PWD/target/embed" cargo build --release

cp "target/release/pocketbox$exe" "$out/pocketbox.new$exe"
if [ "$(uname)" = Darwin ]; then
	# Without the entitlement it still runs, without the hypervisor. SIGN names an identity.
	codesign --force --sign "${SIGN:--}" --entitlements scripts/pocketbox.entitlements "$out/pocketbox.new$exe"
fi
mv "$out/pocketbox.new$exe" "$out/pocketbox$exe"
ls -l "$out/pocketbox$exe"

#!/bin/sh
# Prepare one guest, then link it into the requested host artifacts in one Cargo invocation.
set -eu
cd "$(dirname "$0")/.."
mode=${1:-all}
case "$mode" in
    cli) set -- -p pocketbox-cli ;;
    lib) set -- -p pocketbox-c ;;
    all) set -- -p pocketbox-cli -p pocketbox-c ;;
    *) echo "usage: scripts/core.sh [cli|lib|all]" >&2; exit 2 ;;
esac
exe=
python=python3
case $(uname) in
MINGW*|MSYS*)
    python=python
    exe=.exe
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
    ;;
esac
export POCKETBOX_CACHE_DIR="${POCKETBOX_CACHE_DIR:-$PWD/target/guest}"
unset POCKETBOX_CORE_ID
scripts/kernel.sh
POCKETBOX_EMBED="" cargo build --locked --release -p pocketbox-cli
"target/release/pocketbox$exe" embed-files ${OFFLINE:+--offline} target/embed
POCKETBOX_CORE_ID=$("$python" scripts/core.py id)
export POCKETBOX_CORE_ID
POCKETBOX_EMBED="$PWD/target/embed" cargo build --locked --release "$@"

out=target/dist
mkdir -p "$out"
if [ "$mode" != lib ]; then
    cp "target/release/pocketbox$exe" "$out/pocketbox.new$exe"
    if [ "$(uname)" = Darwin ]; then
        codesign --force --sign "${SIGN:--}" --entitlements scripts/pocketbox.entitlements "$out/pocketbox.new$exe"
    fi
    mv "$out/pocketbox.new$exe" "$out/pocketbox$exe"
    test "$("$out/pocketbox$exe" core-id)" = "$POCKETBOX_CORE_ID"
fi
if [ "$mode" != cli ]; then
    "$python" scripts/core.py stage "$POCKETBOX_CORE_ID"
fi

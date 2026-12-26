#!/bin/sh
# Build the unreleased kernel once, before the Rust build. The resulting
# unkernel.wasm is portable across all the Rust build hosts.
set -eu
cd "$(dirname "$0")/.."
cache=${POCKETBOX_CACHE_DIR:-$PWD/target/guest}
out=$cache/v0.3.0-261222-a7fd3fa/unkernel.wasm
pin=addeec77894011e974afb2c31cfc42ae9f5199c53fde87a7ceb11c0b08598821
verify() {
    [ -f "$1" ] || return 1
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum <"$1")
    else
        actual=$(shasum -a 256 <"$1")
    fi
    [ "${actual%% *}" = "$2" ]
}
verify "$out" "$pin" && exit 0
if [ -n "${OFFLINE:-}" ]; then
    echo "Missing or mismatched $out in offline mode" >&2
    exit 1
fi
inputs=$PWD/target/kernel-inputs
mkdir -p "$inputs" "$(dirname "$out")"
fetch() {
    file=$inputs/$1
    verify "$file" "$2" && return
    curl -fsSL --proto '=https' --retry 3 "$3" -o "$file.tmp"
    verify "$file.tmp" "$2" || { echo "Checksum mismatch for $1" >&2; exit 1; }
    mv "$file.tmp" "$file"
}
fetch unkernel.tar.gz 6a3edeb1f33305db7d1bef97e61de6ca17f872402504c451626cd1db0911e2c1 \
    https://codeload.github.com/pithings/unkernel/tar.gz/a7fd3fa4192e11c239b2aca9126d99271acd2cfb
fetch linux.tar.xz 92e118f37ec9971bb20f91144cc5907fac4af7899f60109681ce2462e0e22eec \
    https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.8.tar.xz
fetch llvm.tar.gz 9dd0aba32a0c2b9e8e808e9b67502cc977f22220f67268bbfd937fa07e5ee6ce \
    https://codeload.github.com/llvm/llvm-project/tar.gz/ca7933e47d3a3451d81e72ac174dcb5aa28b59d1
fetch base.wasm a0a4efd7c0d321fab7fb1d287659550586fc7aad0cd41c645fe0e3f090ba12ab \
    https://github.com/pithings/unkernel/releases/download/v0.3.0-261130-3ef745b/unkernel.wasm
case $(docker info --format '{{.Architecture}}') in
    aarch64|arm64)
        arch=aarch64
        zig=ea4b09bfb22ec6f6c6ceac57ab63efb6b46e17ab08d21f69f3a48b38e1534f17
        binaryen=9dee1c7735f4aaff2a18bd62b6087147f49dff66e709de436ffa7560a208c4df ;;
    x86_64|amd64)
        arch=x86_64
        zig=70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00
        binaryen=1d36402f83ccef82f7d53ed5cc4a1f55b73b4e9e141e469397cdcdc33d46f6dd ;;
    *) echo 'Need a Linux Docker builder on arm64 or x86_64' >&2; exit 1 ;;
esac
fetch zig.tar.xz "$zig" "https://ziglang.org/download/0.16.0/zig-$arch-linux-0.16.0.tar.xz"
fetch binaryen.tar.gz "$binaryen" "https://github.com/WebAssembly/binaryen/releases/download/version_134.a/binaryen-version_134.a-$arch-linux.tar.gz"
trap 'rm -f "$out.tmp"' EXIT
docker run --rm -v "$inputs:/inputs:ro" -v "$PWD/scripts/kernel:/scripts:ro" \
    debian:sid-slim@sha256:519babd7eb8bea95d110bfcd2c322c1a4ddb453dcba0aec454073917eec5d28a \
    bash -c 'cp -r /scripts /build && exec bash /build/build.sh' >"$out.tmp"
verify "$out.tmp" "$pin" || { echo "Unexpected kernel digest" >&2; exit 1; }
mv "$out.tmp" "$out"

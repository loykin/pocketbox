#!/bin/sh
# Get the kernel once, before the Rust build: from our release of it, or built with Docker where
# there is none yet, or with --build. unkernel.wasm is the same on all the Rust build hosts.
set -eu
cd "$(dirname "$0")/.."
cache=${POCKETBOX_CACHE_DIR:-$PWD/target/guest}
out=$cache/v0.3.0-261229-688b42a/unkernel.wasm
# The tag whose release has it, see .github/workflows/kernel-release.yml. Other files in the bundle
# of the same kernel need another name, with -2 at the end.
release=kernel-7.4-261229-688b42a
pin=9e8171f9f2754424805ae17fe13daed2afe81dc73897c3671557c44002a974c8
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
trap 'rm -f "$out.tmp"' EXIT
if [ "${1-}" != --build ]; then
    url=https://github.com/loykin/pocketbox/releases/download/$release/unkernel.wasm
    mkdir -p "$(dirname "$out")"
    if curl -fsSL --proto '=https' --retry 3 "$url" -o "$out.tmp"; then
        verify "$out.tmp" "$pin" || { echo "Checksum mismatch for $url" >&2; exit 1; }
        mv "$out.tmp" "$out"
        exit 0
    fi
    echo "No kernel from $url, so it is built with Docker" >&2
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
fetch unkernel.tar.gz 0468259bf301662053878b521cde8899b001ed0895ce2906ac8a63f99b3f7b5d \
    https://codeload.github.com/pithings/unkernel/tar.gz/688b42a077518df47f421e04b916966f31f05f9d
fetch linux.tar.xz 59e4a4492710120c2bbbb4308a230137d40e5c3addfda656ef443153f02c5db6 \
    https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.4.tar.xz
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
docker run --rm -v "$inputs:/inputs:ro" -v "$PWD/scripts/kernel:/scripts:ro" \
    debian:sid-slim@sha256:519babd7eb8bea95d110bfcd2c322c1a4ddb453dcba0aec454073917eec5d28a \
    bash -c 'cp -r /scripts /build && exec bash /build/build.sh' >"$out.tmp"
verify "$out.tmp" "$pin" || { echo "Unexpected kernel digest" >&2; exit 1; }
mv "$out.tmp" "$out"

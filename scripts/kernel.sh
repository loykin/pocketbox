#!/bin/sh
# Get the guest of guest.json once, before the Rust build: from our release of it, or from where its
# files were before. The kernel is built with Docker where there is none yet, or with --build. The
# files are the same on all the Rust build hosts.
set -eu
cd "$(dirname "$0")/.."
cache=${POCKETBOX_CACHE_DIR:-$PWD/target/guest}
case $(uname) in MINGW* | MSYS*) python=python ;; *) python=python3 ;; esac
values=$("$python" scripts/guest.py shell)
eval "$values"
out=$cache/v$version/unkernel.wasm
alpine=$cache/v$version/alpine.erofs
verify() {
    [ -f "$1" ] || return 1
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum <"$1")
    else
        actual=$(shasum -a 256 <"$1")
    fi
    [ "${actual%% *}" = "$2" ]
}
# get FILE SHA256 URL...: from the first place that has the right one.
get() {
    file=$1 sha=$2
    shift 2
    verify "$file" "$sha" && return
    if [ -n "${OFFLINE:-}" ]; then
        echo "Missing or mismatched $file in offline mode" >&2
        return 1
    fi
    mkdir -p "$(dirname "$file")"
    for url; do
        # With --retry, the curl of macOS says that all is well after an answer like 404.
        if curl -fsSL --proto '=https' --retry 3 "$url" -o "$file.tmp" && [ -f "$file.tmp" ]; then
            if verify "$file.tmp" "$sha"; then
                mv "$file.tmp" "$file"
                return
            fi
            echo "Checksum mismatch for $url" >&2
        else
            echo "Not at $url, so somewhere else is tried" >&2
        fi
        rm -f "$file.tmp"
    done
    return 1
}
trap 'rm -f "$out.tmp"' EXIT
# The addresses are words.
# shellcheck disable=SC2086
get "$alpine" "$alpine_sha" $alpine_urls || { echo "No Alpine image" >&2; exit 1; }
verify "$out" "$unkernel_sha" && exit 0
if [ "${1-}" != --build ]; then
    # shellcheck disable=SC2086
    get "$out" "$unkernel_sha" $unkernel_urls && exit 0
    [ -z "${OFFLINE:-}" ] || exit 1
    echo "No release has the kernel, so it is built with Docker" >&2
fi
inputs=$PWD/target/kernel-inputs
fetch() {
    name=$1
    shift
    get "$inputs/$name" "$@" || { echo "Cannot get $name" >&2; exit 1; }
}
fetch unkernel.tar.gz 0468259bf301662053878b521cde8899b001ed0895ce2906ac8a63f99b3f7b5d \
    https://codeload.github.com/pithings/unkernel/tar.gz/688b42a077518df47f421e04b916966f31f05f9d
fetch linux.tar.xz 59e4a4492710120c2bbbb4308a230137d40e5c3addfda656ef443153f02c5db6 \
    https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.4.tar.xz
fetch llvm.tar.gz 9dd0aba32a0c2b9e8e808e9b67502cc977f22220f67268bbfd937fa07e5ee6ce \
    https://codeload.github.com/llvm/llvm-project/tar.gz/ca7933e47d3a3451d81e72ac174dcb5aa28b59d1
# Its initramfs and disk template are used, see scripts/kernel/bundle.py.
# shellcheck disable=SC2086
fetch base.wasm "$base_sha" $base_urls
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
verify "$out.tmp" "$unkernel_sha" || { echo "Unexpected kernel digest" >&2; exit 1; }
mv "$out.tmp" "$out"

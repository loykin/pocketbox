#!/bin/sh
# Tries the library that scripts/lib.sh made: a program in C, linked both ways, Python on a Mac, and
# the Go module.
#
# On Windows it needs the gcc of MinGW, which has only the shared library.
set -eu
cd "$(dirname "$0")/.."
root=$PWD
lib=$root/target/dist/lib
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The library has all it needs.
export POCKETBOX_CACHE_DIR="$work/cache" UNKERNEL_RS_CACHE_DIR="$work/cache"
export POCKETBOX_DATA_DIR="$work/data"

c() {
	out=$1
	shift
	"${CC:-cc}" -std=c11 -Wall -Wextra -Werror -I"$lib" crates/pocketbox-c/tests/test.c -o "$out" "$@"
}
# With a folder for its boxes.
try() {
	folder="$1-test boxes"
	mkdir "$folder"
	"$1" "$folder"
	test -f "$folder/copy.qcow2"
}
signed() {
	codesign --force --sign - --entitlements scripts/pocketbox.entitlements "$1" 2>/dev/null
}

go=$work/go.test
case $(uname) in
Darwin)
	c "$work/shared" "$lib/libpocketbox_c.dylib" -Wl,-rpath,"$lib"
	c "$work/linked" "$lib/libpocketbox_c.a" -framework Hypervisor -liconv
	go vet ./...
	CGO_ENABLED=0 go test -c -o "$go" .
	try "$work/shared" # The JIT, without the entitlement.
	# Apple's own, which macOS lets do less than others.
	/usr/bin/python3 crates/pocketbox-c/tests/test.py "$lib/libpocketbox_c.dylib"
	"$go" -test.v
	for file in "$work/linked" "$go"; do
		signed "$file"
	done
	try "$work/linked"
	"$go" -test.v
	;;
Linux)
	c "$work/shared" "$lib/libpocketbox_c.so" -Wl,-rpath,"$lib"
	c "$work/linked" "$lib/libpocketbox_c.a" -lgcc_s -lutil -lrt -lpthread -lm -ldl
	go vet ./...
	# The detector of races needs cgo. scripts/sdk.py builds without it.
	go test -race -c -o "$go" .
	try "$work/shared"
	try "$work/linked"
	"$go" -test.v
	;;
*)
	export CC="${CC:-gcc}" CGO_ENABLED=0
	c "$work/shared.exe" -municode "$lib/pocketbox_c.dll"
	go vet ./...
	go test -c -o "$go.exe" .
	(export PATH="$lib:$PATH" && try "$work/shared.exe")
	"$go.exe" -test.v
	;;
esac
# Go keeps the library there, and nobody anything else.
test "$(ls "$work/cache")" = lib

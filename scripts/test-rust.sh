#!/bin/sh
# Builds a project of its own that uses the library, and runs the program alone: without a cache,
# and without a network where that can be taken away from a program.
#
# It uses the guest files in POCKETBOX_CACHE_DIR if they are there, or downloads them.
set -eu
cd "$(dirname "$0")/.."
root=$PWD
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/app/src" "$work/alone"
exe=
case $(uname) in
MINGW* | MSYS*)
	exe=.exe
	root=$(cygpath -m "$root")
	;;
esac
cat >"$work/app/Cargo.toml" <<EOF
[package]
name = "consumer"
version = "0.1.0"
edition = "2024"

[dependencies]
pocketbox = { path = "$root" }

[workspace]
EOF
cp examples/uppercase.rs "$work/app/src/main.rs"
# The versions that are tested here. With FRESH set those that a new project gets today.
[ -n "${FRESH:-}" ] || cp Cargo.lock "$work/app"
(
	cd "$work/app"
	unset POCKETBOX_EMBED
	cargo build --release --target-dir "$root/target/consumer"
)
cp "target/consumer/release/consumer$exe" "$work/alone"

export POCKETBOX_CACHE_DIR="$work/cache" UNKERNEL_RS_CACHE_DIR="$work/cache"
# For systems without one of the ways below: nobody listens there.
export HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
# Only root may take it away, and what runs there is this user again.
without_network() {
	sudo -n unshare -n setpriv --reuid="$(id -u)" --regid="$(id -g)" --clear-groups "$@"
}
alone() {
	if [ "$(uname)" = Darwin ]; then
		sandbox-exec -p '(version 1)(allow default)(deny network-outbound (remote ip))' "$@"
	elif [ "$(uname)" = Linux ] && without_network true 2>/dev/null; then
		without_network env HOME="$HOME" POCKETBOX_CACHE_DIR="$POCKETBOX_CACHE_DIR" \
			UNKERNEL_RS_CACHE_DIR="$UNKERNEL_RS_CACHE_DIR" "$@"
	else
		"$@"
	fi
}
cd "$work/alone"
# The second start has the kernel that the first one compiled.
for start in first second; do
	test "$(alone "./consumer$exe")" = HELLO
	echo "the $start start passed"
done
# Nothing but that kernel was put there.
test -z "$(find "$work/cache" -type f ! -name '*.cwasm' ! -name '*.key' ! -name '*.lock')" || {
	find "$work/cache" -type f >&2
	exit 1
}
# It starts where nothing can be kept, too.
: >"$work/file"
test "$(POCKETBOX_CACHE_DIR="$work/file/cache" UNKERNEL_RS_CACHE_DIR="$work/file/cache" alone "./consumer$exe")" = HELLO
echo "a start without a place for a cache passed"

#!/bin/sh
# All checks before a push: lints, tests, and the single file by itself. The CI does the same on
# Windows and Linux; on a Mac this is the only one, and it tests the hypervisor and the JIT.
#
# The guest is built once to target/guest, unless the cache variables name another place.
set -eu
cd "$(dirname "$0")/.."

# As cargo's runner: only a program with the entitlement gets the hypervisor.
if [ "${1-}" = --signed ]; then
	shift
	for file in "$1" target/release/pocketbox target/release/unkernel-rs; do
		codesign --force --sign - --entitlements scripts/pocketbox.entitlements "$file" 2>/dev/null
	done
	cd "$OLDPWD"
	exec "$@"
fi

export POCKETBOX_CACHE_DIR="${POCKETBOX_CACHE_DIR:-$PWD/target/guest}"
export UNKERNEL_RS_CACHE_DIR="${UNKERNEL_RS_CACHE_DIR:-$POCKETBOX_CACHE_DIR}"
# The tests use the guest in the cache.
export POCKETBOX_EMBED=
unset POCKETBOX_HV POCKETBOX_JIT POCKETBOX_STATS

# Variables for one of these functions are set in a subshell: before the name of a function, some
# shells keep them.
step() {
	printf '\n== %s\n' "$*"
}
tests() {
	cargo test --release --locked --workspace --no-fail-fast "$@"
}
# The command, and the VM library with our engine, which it does not prefer by itself.
machines() {
	tests "$@" --test cli --test library
	(
		export POCKETBOX_JIT=1
		tests "$@" --test integration --test lab_switch --test custom_net_device -- \
			--skip smp_guest_runs_concurrent_jobs_with_jit \
			--skip cranelift_jit_compiles_blocks_without_errors
	)
}

step Lints
cargo fmt --all -- --check
sh scripts/check-host.sh
python3 scripts/test_core.py
cargo clippy --release --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --release --locked --no-deps -p pocketbox --lib

step Build
scripts/kernel.sh
tests --no-run
target/release/pocketbox fetch-guest

step Engine and unit tests
tests --lib --bins --test contract --test stops

hypervisor=
if [ "$(uname -sm)" = "Darwin arm64" ] && [ "$(sysctl -n kern.hv_support)" = 1 ]; then
	hypervisor=1
	step Machines on the hypervisor
	machines --config "target.aarch64-apple-darwin.runner = ['$PWD/scripts/check.sh', '--signed']"
fi

step Machines on the JIT
(
	export POCKETBOX_HV=0
	machines
)

# These look at the counters of the library's own JIT, which ours replaces.
step "The library's own JIT"
(
	export POCKETBOX_JIT=0
	tests --test integration -- _jit
)

step "A Rust program with the library"
scripts/test-rust.sh

step "Core, CLI and SDKs"
scripts/core.sh
box=$PWD/target/dist/pocketbox
scripts/test-c.sh
python3 scripts/sdk.py --cli "$box"
step Single file
alone=$(mktemp -d)
trap 'rm -rf "$alone"' EXIT
cd "$alone"
export POCKETBOX_CACHE_DIR="$alone/cache" UNKERNEL_RS_CACHE_DIR="$alone/cache"
POCKETBOX_STATS=1 "$box" exec -- uname -a 2>stats
if [ -n "$hypervisor" ] && ! grep -q '^hypervisor: [1-9]' stats; then
	echo "it did not use the hypervisor" >&2
	exit 1
fi
test ! -e cache
echo hello >note
"$box" pack -o packed --add note:/opt/note --run 'echo made > /etc/made' -- exec -- cat /etc/made /opt/note
test "$(./packed | tr '\n' ' ')" = "made hello "

step All passed

#!/usr/bin/env bash
# test.sh PROGRAM GUEST [PART...]: runs the tests in GUEST/x86.ext4 on the kernel
# GUEST/unkernel.wasm with PROGRAM, the `unkernel-rs` of this repository, on Linux and in Git Bash
# on Windows. All parts run even if one fails; the output of each is also in GUEST/log.
set -uo pipefail

program=$1
guest=$2
shift 2
[ $# -gt 0 ] || set -- faults operations times program kwtest abitest emulator
mkdir -p "$guest/log"
# Not the engine for arm64, which patches a kernel of its own
export POCKETBOX_JIT=0 POCKETBOX_STATS=1
# Git Bash would make Windows paths of those in the guest.
export MSYS_NO_PATHCONV=1

# What fails for being slow: the emulator takes these instructions.
KNOWN='^FAIL MOV SS sled'

run() {
	timeout 900 "$program" exec --bundle "$guest/unkernel.wasm" --distro-file "$guest/x86.ext4" \
		--mem 1024 --cpus 2 --timeout-ms 840000 -- "$@" 2>&1 | tr -d '\r'
}
# has FILE COUNT PATTERN
has() {
	local n
	n=$(grep -cE "$3" "$1")
	[ "$n" = "$2" ] || { echo "  expected $2 of: $3, there are $n"; return 1; }
}
faults() {
	has "$1" 2 '^(movaps|paddd): 0 wrong$' && has "$1" 1 '^div: signal 8$'
}
# A test of the kernel's: it has to come to its end, and nothing new may fail.
kernel_test() {
	has "$1" 1 "^$2: .*failure" || return
	! grep '^FAIL' "$1" | grep -vE "$KNOWN"
}
check() {
	case $1 in
	faults | emulator) faults "$2" ;;
	operations) has "$2" 10 ' ns$' ;;
	times) has "$2" 3 ' s, rc 0, ' && has "$2" 1 '^shell .* 1000000' && has "$2" 1 '^gzip .* 2d177d49a58062ebfa76be01378fb873' ;;
	program) has "$2" 1 '^ *20 .* 1 800000 8\.841761994e\+30 5$' ;;
	kwtest) kernel_test "$2" kwtest ;;
	abitest) kernel_test "$2" "abitest x86_64" ;;
	esac
}

failed=()
for part in "$@"; do
	log=$guest/log/$part
	echo "== $part"
	start=$SECONDS
	case $part in
	faults | operations) run "/t/$part" ;;
	times | program) run /bin/sh "/t/$part.sh" ;;
	kwtest | abitest) run "/usr/bin/$part-x86_64" ;;
	emulator) POCKETBOX_X86=emulator run /t/faults ;;
	*) echo "no such part"; exit 2 ;;
	esac > "$log"
	code=$?
	# Without what went well, and the instructions left to the emulator
	grep -vE '^(ok|PASS)|^  [0-9]+ \[' "$log" | cut -c1-300 | tail -80
	echo "-- exit $code after $((SECONDS - start)) s, $(grep -cE '^(ok|PASS)' "$log") passed"
	if check "$part" "$log"; then
		echo "-- $part is right"
	else
		echo "-- $part is WRONG"
		failed+=("$part")
	fi
done
[ ${#failed[@]} = 0 ] || { echo "Wrong: ${failed[*]}"; exit 1; }

#!/usr/bin/env bash
# compare.sh PROGRAM GUEST: the seconds for the same work in the same Alpine Linux, once for arm64
# on the engine and the released kernel that pocketbox has, once for x86-64 on this one. On Linux
# also without a VM, which is what a hypervisor could reach at best.
set -uo pipefail

program=$1
guest=$2
rounds=3
mkdir -p "$guest/log"
export MSYS_NO_PATHCONV=1

arm64() {
	POCKETBOX_JIT=1 "$program" exec --distro-file "$guest/arm64.ext4" --mem 1024 --cpus 2 --timeout-ms 600000 -- "$@"
}
x86() {
	POCKETBOX_JIT=0 "$program" exec --bundle "$guest/unkernel.wasm" --distro-file "$guest/x86.ext4" \
		--mem 1024 --cpus 2 --timeout-ms 600000 -- "$@"
}
native() {
	sudo taskset -c 0,1 chroot "$guest/native" "$@"
}
kinds=(arm64 x86)
if [ "$(uname -s)" = Linux ]; then
	mkdir -p "$guest/native"
	sudo mount -o loop,ro "$guest/x86.ext4" "$guest/native"
	sudo mount -t proc proc "$guest/native/proc"
	sudo mount --bind /dev "$guest/native/dev"
	sudo mount -t tmpfs tmpfs "$guest/native/tmp"
	trap 'sudo umount "$guest"/native/{tmp,dev,proc} "$guest/native"' EXIT
	kinds+=(native)
fi

for kind in "${kinds[@]}"; do
	$kind /bin/uname -m || exit 1 # and compiles the kernel
	: > "$guest/log/$kind"
done
for ((i = 0; i < rounds; i++)); do
	for kind in "${kinds[@]}"; do
		$kind /bin/sh /t/times.sh 2>&1 | tr -d '\r' >> "$guest/log/$kind"
		# Takes much longer than the others, so once is enough.
		[ $i -gt 0 ] || $kind /bin/sh /t/program.sh 2>&1 | tr -d '\r' >> "$guest/log/$kind"
	done
done

for kind in "${kinds[@]}"; do
	echo "== $kind"
	cat "$guest/log/$kind"
done
echo
echo "Seconds, the median of $rounds; compile once"
printf '%-10s' ''
printf '%10s' "${kinds[@]}"
echo
missing=0
for work in shell gzip spawn compile; do
	printf '%-10s' "$work"
	for kind in "${kinds[@]}"; do
		# "shell 9.30 s, rc 0, ..." and "compile 35.83 s"
		s=$(awk -v w="$work" '$1 == w && ($4 != "rc" || $5 == "0,") { print $2 }' "$guest/log/$kind" |
			sort -n | awk '{ v[NR] = $1 } END { if (NR) print v[int((NR + 1) / 2)] }')
		[ -n "$s" ] || missing=1
		printf '%10s' "${s:--}"
	done
	echo
done
[ $missing = 0 ] || { echo "Something did not run"; exit 1; }

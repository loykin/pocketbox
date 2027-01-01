#!/usr/bin/env bash
# measure.sh OLD NEW KERNEL [ROUNDS]: seconds for the programs in ./arm64 and ./amd64, the least of
# all rounds. OLD is a released pocketbox with QEMU packed into it, NEW one built here.
set -euo pipefail
old=$1 new=$2 kernel=$3
here=$(cd "$(dirname "$0")" && pwd)
# Git Bash would make Windows paths of those in the guest.
export MSYS_NO_PATHCONV=1
cp "$here/guest.sh" .
guest() {
	local name=$1 box=$2; shift 2
	"$box" exec "${more[@]}" --mem 1500 --timeout-ms 400000 -m .:/b -- sudo sh /b/guest.sh "$@" 2>&1 </dev/null |
		tr -d '\r' | sed "s/^/$name /" | tee -a all.txt || echo "$name did not end well" | tee -a all.txt
}
: >all.txt
for _ in $(seq "${4:-2}"); do
	more=(--cpus 2); guest old-arm64 "$old" arm64; guest qemu "$old" amd64
	more=(--cpus 2 --bundle "$kernel"); guest new-arm64 "$new" arm64; guest new-x86 "$new" amd64 native
done
awk 'NF == 4 && $3 ~ /^[0-9.]+$/ {
	k = $2 " " $1; if (!(k in m) || $3 < m[k]) m[k] = $3
	if (!($2 in seen)) { seen[$2]; order[++n] = $2 }
	if (($2 in sum) && sum[$2] != $4) bad[$2]; else sum[$2] = $4
} END {
	printf "| %-13s | %9s | %9s | %9s | %9s |\n|---|---:|---:|---:|---:|\n", "", "new x86", "QEMU", "new arm64", "old arm64"
	for (i = 1; i <= n; i++) { p = order[i]
		printf "| %-13s | %9s | %9s | %9s | %9s |%s\n", p, m[p " new-x86"], m[p " qemu"], m[p " new-arm64"], m[p " old-arm64"], (p in bad) ? " RESULTS DIFFER" : "" }
}' all.txt | tee table.md

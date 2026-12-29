#!/usr/bin/env bash
# How long one waits for short commands, as with a toolbox: scripts/toolbox-speed.sh POCKETBOX [git]
#
# In a VM of their own, in a box that is started for each, and in one that runs already; then for
# many small files in a shared folder and on the box's own disk. With `git`, `git status` too, for
# which Git is installed from alpinelinux.org. Prints milliseconds, the median first, and all.
set -euo pipefail

box=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
git=${2:-}
# Git Bash would make Windows paths of those in the guest.
export MSYS_NO_PATHCONV=1
dir=$(mktemp -d)
holder=
finish() {
	if [ "$holder" ]; then
		# Not the whole path, which Windows would not know.
		cd "$dir"
		"$box" stop a.qcow2 >/dev/null 2>&1 || kill "$holder" 2>/dev/null || true
		wait "$holder" 2>/dev/null || true
	fi
	rm -rf "$dir" 2>/dev/null || true
}
trap finish EXIT
cd "$dir"

# NAME COUNT COMMAND...
measure() {
	local name=$1 count=$2 all="" sorted
	shift 2
	for _ in $(seq "$count"); do
		local TIMEFORMAT=%R took
		took=$({ time "$@" >out.txt 2>err.txt </dev/null; } 2>&1) || {
			echo "$name failed:" >&2
			cat out.txt err.txt >&2
			exit 1
		}
		all="$all $(echo "$took" | tr -d . | sed 's/^0*\(.\)/\1/')"
	done
	# shellcheck disable=SC2086
	sorted=$(printf '%s\n' $all | sort -n | sed -n "$(((count + 1) / 2))p")
	printf '%-44s %7s   (%s)\n' "$name" "$sorted" "${all# }"
}

mkdir work
for d in $(seq 20); do
	mkdir "work/$d"
	for f in $(seq 50); do echo "file $f of $d" >"work/$d/$f.txt"; done
done

uname -sm
echo "milliseconds                                  median   (each)"
measure "nothing, on the host" 5 "$BASH" -c true
measure "a VM of its own: true" 7 "$box" exec -- true
"$box" new a.qcow2 >/dev/null
if [ "$git" ]; then
	"$box" open a.qcow2 --trust --allow-host alpinelinux.org --no-work -- true >/dev/null
	"$box" open a.qcow2 --no-work --user root -- apk add git >/dev/null
fi
measure "a box started for it: true" 5 "$box" open a.qcow2 --no-work -- true

cd work
"$box" open ../a.qcow2 -- sh -c 'echo ready; sleep 600' >../ready.txt 2>&1 </dev/null &
holder=$!
for _ in $(seq 600); do
	grep -q ready ../ready.txt && break
	kill -0 "$holder" 2>/dev/null || { cat ../ready.txt >&2; exit 1; }
	sleep 0.1
done
in_box() { measure "$1" 7 "$box" open ../a.qcow2 -- sh -c "$2"; }
in_box "a box that runs: true" true
in_box "  1000 files, shared: look at each" 'find /work -type f -exec stat -c %s {} + | wc -l'
in_box "  1000 files, shared: read each" 'grep -r nothing /work; true'
"$box" open ../a.qcow2 -- cp -r /work /home/user/copy
in_box "  1000 files, own disk: look at each" 'find ~/copy -type f -exec stat -c %s {} + | wc -l'
in_box "  1000 files, own disk: read each" 'grep -r nothing ~/copy; true'
if [ "$git" ]; then
	"$box" open ../a.qcow2 -- sh -c 'cd /work && git init -q && git add .'
	in_box "  1000 files, shared: git status" 'cd /work && git status --short'
	"$box" open ../a.qcow2 -- sh -c 'cd ~/copy && git init -q && git add .'
	in_box "  1000 files, own disk: git status" 'cd ~/copy && git status --short'
	measure "git status, on the host" 5 git status --short
fi

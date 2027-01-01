#!/bin/sh
# The source of what is in the executable and not in this repository: the kernel, unkernel and
# the packages of the Alpine image, as listed in guest.txt.
#
#   sources.sh fetch DIR     puts it into DIR, which must not exist (about 220 MB)
#   sources.sh check         only asks whether each file is still there
#   sources.sh compare EXE   whether the guest in EXE has the kernel and the packages listed
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
list=$root/scripts/release/guest.txt

fail() {
	echo "sources.sh: $*" >&2
	exit 1
}

# rows KIND: the fields of these rows, without the kind.
rows() {
	sed -n "s/^$1 //p" "$list"
}

# The commit in the version of unkernel the executable is built with has to be the one listed.
commit=$(rows git | sed -n 's/^unkernel \([0-9a-f]*\) .*/\1/p')
version=$(sed -n 's/^pub const DEFAULT_UNKERNEL_VERSION: &str = "\(.*\)";$/\1/p' \
	"$root/third_party/unkernel-rs/src/cache.rs")
case $commit in
"${version##*-}"?*) [ -n "$version" ] || fail "no unkernel version in cache.rs" ;;
*) fail "guest.txt is about unkernel $commit, the executable has $version" ;;
esac

# checkout REPOSITORY COMMIT PATH OUT: PATH at COMMIT (all with .) as the archive OUT. Git checks
# what it gets against the commit, and gets no more of a large repository than PATH.
checkout() {
	git init -q --bare "$tmp/git"
	git -C "$tmp/git" remote add origin "$1"
	if [ "$3" = . ]; then
		git -C "$tmp/git" fetch -q --depth 1 origin "$2"
	else
		git -C "$tmp/git" fetch -q --depth 1 --filter=tree:0 origin "$2"
	fi
	git -C "$tmp/git" archive --format=tar.gz --prefix="$(basename "$4" .tar.gz)/" -o "$4" "$2" "$3"
	rm -rf "$tmp/git"
}

fetch() {
	[ ! -e "$1" ] || fail "$1 exists"
	mkdir -p "$1/files" "$1/aports"
	out=$(cd "$1" && pwd)
	tmp=$(mktemp -d)
	trap 'rm -rf "$tmp"' EXIT

	rows file | while read -r name digest url; do
		curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' -o "$out/files/$name" "$url"
		echo "${digest#*:}  $out/files/$name" | shasum -a "$(echo "${digest%%:*}" | tr -d '[:lower:]')" -c -
	done
	checkout "$(rows git | sed -n 's/^unkernel [^ ]* //p')" "$commit" . "$out/unkernel-$version.tar.gz"
	checkout "$(rows git | sed -n 's/^userspace [^ ]* //p')" "$(rows git | sed -n 's/^userspace \([^ ]*\) .*/\1/p')" . "$out/userspace.tar.gz"
	aports=$(rows git | sed -n 's/^aports [^ ]* //p')
	rows apk | cut -d' ' -f3,4 | sort -u | while read -r origin at; do
		checkout "$aports" "$at" "main/$origin" "$out/aports/$origin.tar.gz"
		echo "aports/$origin.tar.gz"
	done
	git -C "$root" archive --format=tar.gz --prefix=pocketbox/ -o "$out/pocketbox.tar.gz" HEAD
	cp "$list" "$out/guest.txt"
	cp "$root/scripts/release/SOURCES.md" "$out/README.md"
}

check() {
	rows file | while read -r name _ url; do
		curl -fsSIL --retry 3 -o /dev/null "$url" || fail "$name is not at $url"
		echo "$name"
	done
}

compare() {
	linux=$(rows file | sed -n 's/^linux-\(.*\)\.tar\.xz .*/\1/p')
	# The first of a series is 7.4 at kernel.org, and calls itself 7.4.0.
	case $linux in *.*.*) ;; *) linux=$linux.0 ;; esac
	release=$("$1" exec -- uname -r)
	[ "$release" = "$linux+" ] || fail "the kernel is $release, guest.txt has $linux"
	# Of each package: name, version, origin, commit, licence.
	tmp=$(mktemp -d)
	trap 'rm -rf "$tmp"' EXIT
	"$1" exec -- cat /lib/apk/db/installed | tr -d '\r' | awk '
		/^P:/ { p = substr($0, 3) } /^V:/ { v = substr($0, 3) } /^o:/ { o = substr($0, 3) }
		/^c:/ { c = substr($0, 3) } /^L:/ { l = substr($0, 3) }
		/^$/ { if (p) print p, v, o, c, l; p = "" }
		END { if (p) print p, v, o, c, l }' | sort >"$tmp/guest"
	rows apk | sort | diff - "$tmp/guest" || fail "other packages than in guest.txt"
	echo "The guest has Linux $linux and the $(rows apk | wc -l | tr -d ' ') packages of guest.txt."
}

case ${1-} in
fetch | compare) [ $# = 2 ] || fail "$1 what?" ;;
check) ;;
*) fail "fetch DIR, check or compare EXE" ;;
esac
"$@"

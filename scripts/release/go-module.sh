#!/bin/sh
# Puts the files that scripts/gomod.py made for VERSION into DIR where the Go command looks for them,
# which is one GitHub release for all versions. It can be started again after it failed anywhere, and
# never changes a version that is there.
#
# usage: go-module.sh VERSION DIR, with GH_TOKEN and GH_REPO
set -eu
version=$1
dir=$2
tag=go/loykin.github.io/pocketbox/native/@v
there=$(mktemp -d)
trap 'rm -rf "$there"' EXIT

gh api "repos/$GH_REPO/releases" --paginate \
	--jq ".[] | select(.tag_name == \"$tag\") | .tag_name, .assets[].name" >"$there/names"
if ! grep -qFx "$tag" "$there/names"; then
	cat >"$there/notes.md" <<'EOF'
The files of `loykin.github.io/pocketbox/native`, for the Go command. [github.com/loykin/pocketbox](https://github.com/loykin/pocketbox) uses this module, and nobody has to download anything here. The source and the licences of the Linux inside are in the release that the README.md of each version names.
EOF
	gh release create "$tag" --prerelease --target "$GITHUB_SHA" \
		--title "The libraries for Go" --notes-file "$there/notes.md"
fi
# The .info is the last that is put there, and a version is found by it. Without it nobody has seen
# the others.
if grep -qFx "$version.info" "$there/names"; then
	gh release download "$tag" --dir "$there" --pattern "$version.zip" --pattern "$version.mod"
	for file in "$version.zip" "$version.mod"; do
		cmp "$there/$file" "$dir/$file" || {
			echo "::error::$version is there already with other files, and must not change" >&2
			exit 1
		}
	done
	echo "$version is there already, with the same files"
else
	gh release upload "$tag" "$dir/$version.zip" "$dir/$version.mod" --clobber
	gh release upload "$tag" "$dir/$version.info"
fi
{
	sed -n 's/\.info$//p' "$there/names"
	echo "$version"
} | sort -u >"$dir/list"
gh release upload "$tag" "$dir/list" --clobber

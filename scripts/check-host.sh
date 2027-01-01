#!/bin/sh
# Only `pocketbox-host` asks which system it is, or each difference between systems is dealt with
# where it was met, and not where the next one meets it: docs/host.md.
#
# Not looked at: the engine and the VM library, which have to know the system for what they do, build
# scripts, which tell the linker of the system they build for, and tests, which may look at what only
# one system has.
set -eu
cd "$(dirname "$0")/.."

system='(unix|windows|target_(os|family|vendor|env))'
# One for each way to ask. rustfmt may put the parts of a long `cfg` on lines of their own.
status=0
git grep --untracked -nE \
	-e "cfg(_attr)?!?\(.*$system" \
	-e "^[[:space:]]*((not|any|all)\()*$system( = \"[a-z]*\")?\)*,?\$" \
	-e 'cfg_select!' \
	-e 'consts::(OS|FAMILY)|std::os::|libc::|windows_sys::|extern "system"' \
	-e 'raw_os_error|"(HOME|USERPROFILE|APPDATA|LOCALAPPDATA)"' \
	-e "^\[target\..*$system" \
	-- '*.rs' '*Cargo.toml' \
	':!crates/pocketbox-host' ':!crates/pocketbox-cpu' ':!third_party' \
	':!*build.rs' ':!tests' ':!crates/*/tests/*' ':!examples' || status=$?

case $status in
0)
	echo "These ask which system it is. Say in pocketbox-host what is needed of it, and use that: docs/host.md" >&2
	exit 1
	;;
# Nothing was found.
1) ;;
# It could not look, which is not the same.
*) exit "$status" ;;
esac

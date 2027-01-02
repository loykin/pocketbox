#!/bin/sh
# Build target/dist/pocketbox with Linux inside. See scripts/core.sh for a combined build.
exec "$(dirname "$0")/core.sh" cli

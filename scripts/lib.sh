#!/bin/sh
# Build the native libraries and core manifest. See scripts/core.sh for a combined build.
exec "$(dirname "$0")/core.sh" lib

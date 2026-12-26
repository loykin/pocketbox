#!/bin/bash
# Build only kwbox from the same checkout as the kernel. Reuse upstream's
# tool list, compiler flags and link command from guest/base/build.sh.
set -euo pipefail
# shellcheck source=/dev/null
source guest/lib/env.sh
out=/work/vendor/build/initramfs
layer=$out/base/kw/layer
mkdir -p "$layer/usr/bin"
sed -n '/^tools=(/,/kwbox\.c" .*vtest-bridge\.o"/p' guest/base/build.sh >"$out/kwbox.sh"
# shellcheck source=/dev/null
source "$out/kwbox.sh"
test -x "$layer/usr/bin/kwbox"

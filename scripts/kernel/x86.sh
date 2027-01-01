#!/bin/bash
# The guest's files for programs for x86-64 and i386, which this kernel runs itself: the released
# Alpine image is older, and would have QEMU run them. They go into the layer over the image.
set -euo pipefail
# shellcheck source=/dev/null
source guest/lib/env.sh
# shellcheck source=/dev/null
source guest/lib/stage.sh
layer=$build/initramfs/base/kw/layer
alpine=guest/distro/alpine/rootfs
mkdir -p "$layer/etc" "$layer/usr/lib/kw/x86"
# Stand-ins for the loaders, and what gets the real ones with their libraries.
install_x86_ld "$layer"
install -m 755 "$alpine/usr/lib/kw/x86/install" "$layer/usr/lib/kw/x86/install"
install -m 755 "$alpine/etc/kw-binfmt.sh" "$layer/etc/kw-binfmt.sh"
# The newer image has these links. The layer cannot: /lib of other images may be a link itself,
# which a folder in the layer would hide. So Alpine makes them when it starts.
cat >>"$layer/etc/kw-binfmt.sh" <<'EOF'
ld() {
	[ -e "$2" ] || [ -L "$2" ] || { mkdir -p "${2%/*}" && ln -s /usr/lib/kw/x86/ld-$1 "$2"; }
}
ld x86_64 /lib/ld-musl-x86_64.so.1
ld x86_64 /lib64/ld-linux-x86-64.so.2
ld i386 /lib/ld-musl-i386.so.1
ld i386 /lib/ld-linux.so.2
EOF

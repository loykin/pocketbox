#!/usr/bin/env bash
# image.sh UNKERNEL OUT: makes OUT/x86.ext4, an Alpine Linux for x86-64 with a C++ compiler and
# the tests, and OUT/arm64.ext4, the same one for arm64 to compare with. UNKERNEL is where
# kernel.sh has built. Runs on x86-64 and uses sudo to install Alpine's packages.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
unkernel=$1
out=$2
mkdir -p "$out"
work=$(mktemp -d)
trap 'sudo rm -rf "$work"' EXIT

# unpack ARCH SHA256 DIR
unpack() {
	curl -fsSL --retry 3 -o "$work/$1.tar.gz" \
		"https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/$1/alpine-minirootfs-3.25.1-$1.tar.gz"
	echo "$2  $work/$1.tar.gz" | sha256sum -c -
	sudo mkdir "$3"
	sudo tar -xzf "$work/$1.tar.gz" -C "$3"
}
# image ROOT FILE
image() {
	sudo install -d "$1/t" "$1/data"
	sudo install -m 755 "$here/guest/times.sh" "$here/guest/program.sh" "$1/t/"
	sudo install -m 644 "$here/guest/program.cc" "$1/t/"
	# What the /init of unkernel's initramfs asks of a system: its name, a place for a data disk,
	# and an init that starts the server for commands from the host. /usr/lib/kw and kwbox are of
	# the initramfs, which lays them over this.
	echo alpine | sudo tee "$1/usr/lib/kw-distro" > /dev/null
	sudo tee "$1/etc/inittab" > /dev/null <<'EOF'
::sysinit:/usr/lib/kw/rc
::sysinit:/usr/lib/kw/net
::respawn:/usr/bin/kwbox tty serve
::ctrlaltdel:/sbin/reboot
::shutdown:/usr/lib/kw/shutdown
EOF
	rm -f "$2"
	# The guest looks for its system by this label.
	sudo mke2fs -q -t ext4 -L kwroot -d "$1" "$2" 700M
	sudo chown "$(id -u):$(id -g)" "$2"
	ls -l "$2"
}

root=$work/root
unpack x86_64 b1382140c8e6c1b83d2aa7a1e2f1ea96d049110e9e75f79ea64af63ec0fa5a53 "$root"
sudo cp /etc/resolv.conf "$root/etc/resolv.conf"
sudo chroot "$root" /sbin/apk add --no-cache g++

# The packages for arm64 are only unpacked, by the apk for x86-64: their scripts cannot run here,
# and none of these needs its own.
unpack aarch64 ec3045bc27d4fdb0a6f4405f7f8a71058477832225c03f853f062e949d442964 "$root/arm64"
sudo chroot "$root" /sbin/apk add --root /arm64 --arch aarch64 --no-scripts --no-cache g++
sudo mv "$root/arm64" "$work/arm64"
image "$work/arm64" "$out/arm64.ext4"

for t in faults operations; do
	gcc -O2 -static -o "$work/$t" "$here/guest/$t.c"
done
sudo install -d "$root/t"
sudo install -m 755 "$work/faults" "$work/operations" "$root/t/"
# One of them starts another by this path.
sudo install -m 755 "$unkernel"/vendor/build/initramfs/base-test-root/usr/bin/{kwtest-x86_64,abitest-x86_64,abitest32} "$root/usr/bin/"
image "$root" "$out/x86.ext4"

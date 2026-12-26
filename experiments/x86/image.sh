#!/usr/bin/env bash
# image.sh UNKERNEL OUT: makes OUT/x86.ext4, an Alpine Linux for x86-64 with a C++ compiler and
# the tests. UNKERNEL is where kernel.sh has built. Uses sudo to install Alpine's packages.
set -euo pipefail

URL=https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/x86_64/alpine-minirootfs-3.25.1-x86_64.tar.gz
SHA256=b1382140c8e6c1b83d2aa7a1e2f1ea96d049110e9e75f79ea64af63ec0fa5a53

here=$(cd "$(dirname "$0")" && pwd)
unkernel=$1
out=$2
mkdir -p "$out"
work=$(mktemp -d)
trap 'sudo rm -rf "$work"' EXIT

curl -fsSL --retry 3 -o "$work/alpine.tar.gz" "$URL"
echo "$SHA256  $work/alpine.tar.gz" | sha256sum -c -
root=$work/root
mkdir "$root"
sudo tar -xzf "$work/alpine.tar.gz" -C "$root"
sudo cp /etc/resolv.conf "$root/etc/resolv.conf"
sudo chroot "$root" /sbin/apk add --no-cache g++

for t in faults operations; do
	gcc -O2 -static -o "$work/$t" "$here/guest/$t.c"
done
sudo install -d "$root/t"
sudo install -m 755 "$work/faults" "$work/operations" "$here/guest/times.sh" "$here/guest/program.sh" "$root/t/"
sudo install -m 644 "$here/guest/program.cc" "$root/t/"
# What the /init of unkernel's initramfs asks of a system: its name, a place for a data disk, and
# an init that starts the server for commands from the host. /usr/lib/kw and kwbox are of the
# initramfs, which lays them over this.
echo alpine | sudo tee "$root/usr/lib/kw-distro" > /dev/null
sudo mkdir -p "$root/data"
sudo tee "$root/etc/inittab" > /dev/null <<'EOF'
::sysinit:/usr/lib/kw/rc
::sysinit:/usr/lib/kw/net
::respawn:/usr/bin/kwbox tty serve
::ctrlaltdel:/sbin/reboot
::shutdown:/usr/lib/kw/shutdown
EOF
# One of them starts another by this path.
sudo install -m 755 "$unkernel"/vendor/build/initramfs/base-test-root/usr/bin/{kwtest-x86_64,abitest-x86_64,abitest32} "$root/usr/bin/"

rm -f "$out/x86.ext4"
# The guest looks for its system by this label.
sudo mke2fs -q -t ext4 -L kwroot -d "$root" "$out/x86.ext4" 700M
sudo chown "$(id -u):$(id -g)" "$out/x86.ext4"
ls -l "$out/x86.ext4"

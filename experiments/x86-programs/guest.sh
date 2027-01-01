#!/bin/sh
# In the guest, as root: guest.sh arm64|amd64 [native]. Each line is a name, seconds, and a
# checksum of the result. `native` takes the entry away that hands x86-64 programs to QEMU.
a=/tmp/programs; bb=$a/busybox
# What made the files here may have lost that they are programs, as the CI and Windows do.
mkdir $a; cp "/b/$1/calc" "/b/$1/busybox" $a; chmod 755 $a/*
if [ "$2" = native ]; then echo -1 >/proc/sys/fs/binfmt_misc/x86_64; fi
now() { cut -d' ' -f1 /proc/uptime; }
t() {
	n=$1; shift; s=$(now); r=$("$@" 2>&1 | md5sum | cut -c1-8); e=$(now)
	echo "$n $(echo "$s $e" | awk '{printf "%.2f", $2 - $1}') $r"
}
loop() { $bb sh -c 'i=0; while [ $i -lt '"$1"' ]; do i=$((i+1)); done; echo $i'; }
procs() { i=0; while [ $i -lt "$1" ]; do $bb true; i=$((i+1)); done; echo $i; }
gz() { $bb dd if=/dev/zero bs=1M count="$1" 2>/dev/null | $bb gzip | $bb gunzip | $bb sha256sum; }
t fib "$a/calc" fib 34
t memory "$a/calc" mem 10000000
t float "$a/calc" fp 20
t gzip gz 16
t processes procs 100
t loop loop 50000

mkdir -p /tmp/r
tar xf "/b/$1/py.tar" -C /tmp/r
if [ "$1" = amd64 ] && [ "$2" != native ]; then
	# Not with chroot, where the kernel does not find QEMU.
	py() { PYTHONHOME=/tmp/r/usr/local "$(command -v qemu-x86_64)" -L /tmp/r /tmp/r/usr/local/bin/python3 -E -c "$1"; }
else
	py() { chroot /tmp/r /usr/local/bin/python3 -E -c "$1"; }
fi
t python-hi py 'print("hi")'
t python-fib25 py 'f=lambda n:n if n<2 else f(n-1)+f(n-2)
print(f(25))'
t python-ssl py 'import ssl,json,hashlib,sqlite3,threading;print(ssl.OPENSSL_VERSION)'

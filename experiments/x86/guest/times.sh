#!/bin/sh
# Seconds for work of three kinds
t() {
	name=$1
	a=$(cut -d' ' -f1 /proc/uptime)
	sh -c "$2" > /tmp/out 2>&1
	rc=$?
	b=$(cut -d' ' -f1 /proc/uptime)
	echo "$name $(echo "$a $b" | awk '{ printf "%.2f", $2 - $1 }') s, rc $rc, $(tail -c 100 /tmp/out | tr '\n' ' ')"
}
t shell 'i=0; while [ $i -lt 1000000 ]; do i=$((i+1)); done; echo $i'
t gzip 'yes "some text to pack" | head -c 40000000 | gzip -c | gzip -dc | md5sum'
t spawn 'i=0; while [ $i -lt 1500 ]; do /bin/true; i=$((i+1)); done; echo $i'

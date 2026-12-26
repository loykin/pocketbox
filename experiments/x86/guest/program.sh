#!/bin/sh
# Compiles a C++ program and runs it 20 times: every run has to print the same.
a=$(cut -d' ' -f1 /proc/uptime)
g++ -O2 -std=c++20 /t/program.cc -o /tmp/program || exit 1
b=$(cut -d' ' -f1 /proc/uptime)
echo "compile $(echo "$a $b" | awk '{ printf "%.2f", $2 - $1 }') s"
i=0
while [ $i -lt 20 ]; do
	/tmp/program || echo "failed: $?"
	i=$((i+1))
done | sort | uniq -c

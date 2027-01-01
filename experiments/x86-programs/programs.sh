#!/bin/sh
# Makes the programs to measure, for this processor, in $1/arm64 or $1/amd64. Needs Docker.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
case $(uname -m) in aarch64 | arm64) arch=arm64 ;; *) arch=amd64 ;; esac
mkdir -p "$1/$arch"
out=$(cd "$1/$arch" && pwd)
docker run --rm -v "$here:/src:ro" -v "$out:/out" alpine:3.22 sh -c 'apk add -q gcc musl-dev busybox-static &&
	gcc -O2 -static -o /out/calc /src/calc.c -lm && cp /bin/busybox.static /out/busybox && chmod 755 /out/*'
id=$(docker create python:3.13-alpine)
docker export "$id" | docker run --rm -i alpine:3.22 sh -c 'mkdir /r && tar x -C /r && cd /r &&
	tar c --exclude=./proc --exclude=./dev --exclude=./sys .' >"$out/py.tar"
docker rm "$id" >/dev/null

# Build a pocketbox executable from a Dockerfile

Use this route when the Linux environment is already described by a Dockerfile. Docker builds the image. pocketbox reads the saved image and produces an executable for the host. Recipients need only that executable.

## Write the Dockerfile

The [example Dockerfile](../../examples/guide/Dockerfile) uses an image with `/bin/sh` and an ARM64 variant. The [build context](../../examples/guide/.dockerignore) includes only the recipe input and Dockerfile.

```dockerfile
FROM alpine:3.22
WORKDIR /app
COPY report.awk .
ENTRYPOINT ["awk", "-f", "/app/report.awk"]
```

## Build, save and test

Run from the repository root with Docker running. The platform here describes the guest, including on an x64 host.

```sh
cd examples/guide
docker build --platform linux/arm64 -t pocketbox-guide:local .
docker image save -o logbox.tar pocketbox-guide:local
pocketbox pack -f from-image.toml
printf 'INFO test\n' | ./imagebox
```

Expect `lines=1 errors=0`. [from-image.toml](../../examples/guide/from-image.toml) sets `from = "logbox.tar"` and enables stdin. It inherits the image entrypoint. Set `start.command` to override it. Use `docker image save` to preserve the image configuration. A container filesystem export lacks that metadata.

A default root user in the image runs as root in the guest. Configure `USER` or the recipe's `user` if needed. Publish ports explicitly when running a service. Image health checks and volume declarations do not configure pocketbox.

For public images, [use a tagged image directly](../../README.md#from-a-container-image). For the same example with no Docker or downloads, [pack from Alpine](pack.md).

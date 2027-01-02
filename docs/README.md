# pocketbox documentation

[Download pocketbox](../README.md#download) for your host, then [run your first command](guide/README.md). The executable includes Linux. The examples below use a POSIX shell.

| I want to… | Start here |
| --- | --- |
| Run a command and review its edits | [Standard input, mounts and copy-on-write](guide/README.md#work-on-host-files) |
| Keep tools and data between runs | [Boxes, snapshots and recovery](guide/boxes.md) |
| Make a single executable | [Pack a log checker offline](guide/pack.md) |
| Bring an existing container build | [Dockerfile to executable](guide/docker.md) |
| Run Linux inside my application | [Rust, Go, Python and C](api/README.md) |
| Run in a browser tab | [TypeScript experiment](api/browser.md) |
| Upgrade an existing box | [Moving to v0.0.1](migration/v0.0.1.md) |
| Diagnose a failure | [Troubleshooting](guide/troubleshooting.md) |

Read [isolation](isolation.md) before sharing files, enabling the network or accepting a box from someone else. See [examples](../examples/README.md) for larger projects and [the licence](../README.md#licence) before redistributing a build.

## Working on pocketbox

[SDK distribution proposal and installation tests](sdk-distribution.md)

[Build from source](../README.md#building) · [Repository map and tests](../AGENTS.md) · [Host differences](host.md) · [x64 measurements](x64-speed.md) · [Guest pipe wakeups](unkernel-poll.md)

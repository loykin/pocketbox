# Troubleshooting

| Symptom | First check |
| --- | --- |
| A host file is missing | With `exec`, set `-m ./project:/work:ro -w /work`. With `open`, `-w` selects the host directory. A running box keeps the mounts it started with. |
| Changes disappear | `exec` starts fresh. Check for `:cow` or `/tmp`. Save persistent work in [a box](boxes.md). |
| A pipe reads nothing | Use `exec --stdin` or `open -i`. For a packed program, include `--stdin` in `start.options`. |
| A download fails | Check the guest's allowed hosts, including redirect destinations. Check build and runtime permissions separately. |
| A command times out | Try `pocketbox exec -- uname -sm`. Use `--timeout-ms` for a long command and `--vm-timeout-ms` for a slow VM startup. |
| An image fails to pack | Check for `linux/arm64` and `/bin/sh`. Follow the [Dockerfile example](docker.md) to save the image. |
| A port refuses connections | Check `pocketbox status` with the box path, the host port and whether the guest service is listening. |
| A paused box cannot resume | Keep the file intact and use the original executable. See [upgrade notes](../migration/v0.0.1.md). |
| The browser fails to boot | Check JSPI, worker paths, response headers and range support in the [browser guide](../api/browser.md). |

When reporting a problem, include the build version, host OS and architecture, a minimal command, expected result, actual output and exit status. Remove credentials, private paths and environment values. Keep box files and memory snapshots private.

# Pack a log checker offline

Start at the repository root with `pocketbox` on your PATH. [report.awk](../../examples/guide/report.awk) counts lines starting with the field `ERROR`. Alpine already has awk, so this build needs no network.

```sh
cd examples/guide
pocketbox pack
printf 'INFO start\nINFO done\n' | ./logbox
printf 'INFO start\nERROR test\n' | ./logbox
echo "$?"
```

The first run prints `lines=2 errors=0`. The second prints `lines=2 errors=1` and exits with status 1, which a CI job can use to fail the check.

Open [pocketbox.toml](../../examples/guide/pocketbox.toml). The `copy` step reads from the recipe directory. Its relative destination is under `workdir = "/app"`. The start command uses an argument array and `options = ["--stdin"]` passes the input stream through to awk. The output contains Linux and the script. Try running it from another directory without the source files.

## Adapt it

1. Replace the script and update the copy step and start command.
2. For dependencies, put installation steps before copying frequently edited source. See the [Python recipe](../../examples/python/pocketbox.toml).
3. Pack again. A changed file invalidates its step and those after it. Use `--refresh` to rebuild dependencies. Build mounts disable reuse of command results because their contents can change.
4. Keep credentials out of the file tree you copy. Review [redistribution requirements](../../README.md#licence) before sharing.

[Recipe reference](../../README.md#step-by-step) · [Dockerfile route](docker.md) · [Build for other hosts](../../README.md#for-other-systems)

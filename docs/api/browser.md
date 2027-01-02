# Run the guest in a browser with TypeScript

The [example](../../examples/browser/main.ts) boots the kernel and Alpine image from a pocketbox build in a browser. The page uses the [upstream web host](https://github.com/pithings/unkernel/tree/688b42a077518df47f421e04b916966f31f05f9d/js) to run commands locally. The development server only serves static files. This is an experiment with the guest, separate from the native pocketbox API.

## Try it

Use a desktop browser with WebAssembly JSPI, shared memory and Web Workers. Start with a recent Chrome. From the repository root, use Node.js, npm, curl and tar. The first build needs network access. If `target/embed` already contains the matching guest from `scripts/pack.sh`, skip the first line.

```sh
scripts/pack.sh
src=$(mktemp -d)
rev=$(awk '$1 == "git" && $2 == "unkernel" {print $3}' scripts/release/guest.txt)
curl -fsSL "https://codeload.github.com/pithings/unkernel/tar.gz/$rev" -o "$src/source.tar.gz"
tar -xzf "$src/source.tar.gz" -C "$src" --strip-components=1
npm exec --yes --package=esbuild@0.28.2 -- sh examples/browser/build.sh "$src"
node examples/browser/serve.mjs
```

Open [the local page](http://127.0.0.1:4173/). The page starts four virtual CPUs with 256 MiB of guest memory. It shows three results and stops the VM. Reload to start again. Stop the static server with Ctrl-C.

| Command | Expected result |
| --- | --- |
| `uname -sm` | `Linux aarch64` on stdout, exit 0 |
| `tr a-z A-Z` | `HELLO` on stdout, exit 0 |
| `sh -c 'echo fail >&2; exit 7'` | `fail` on stderr, exit 7 |

The build aliases `unkernel/web` to the matching upstream TypeScript source. Run the build again after changing [main.ts](../../examples/browser/main.ts). Keep generated files under `target/browser`. See [licensing](../../README.md#licence) before distributing a kernel or filesystem.

## What changes in the browser

The kernel is already Wasm. It imports memory, scheduling, clocks, device I/O and CPU translation hooks. The browser needs implementations of those imports. Native pocketbox uses Wasmtime and the host CPU engine. The upstream browser runtime supplies the imports, executes ARM64 user programs and handles pipes through `vm.exec`. A native `.cwasm` cache or a packed host executable cannot be loaded as the page's kernel.

| Feature | This example | Extending it |
| --- | --- | --- |
| Commands | Argument arrays, stdin, stdout, stderr and exit status | Add cancellation, limits and streaming for long jobs |
| Storage | Read-only Alpine base with disposable changes | Use browser-backed storage and explicit file import/export |
| Networking | No guest network configured | Treat a network proxy as a separate trust boundary |
| Native boxes | No qcow2, pause or restore integration | Define and test a portable disk and state format before promising compatibility |

A deployed site needs HTTPS, JavaScript module workers, `application/wasm` for the kernel and byte-range responses for the disk. For shared memory the [local server](../../examples/browser/serve.mjs) sets `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`. Check [cross-origin isolation](https://developer.mozilla.org/en-US/docs/Web/API/Window/crossOriginIsolated) if `crossOriginIsolated` is false. If the disk fails to open, check that a range request returns HTTP 206. If a worker fails to load, check that both worker scripts are served beside `main.js`.

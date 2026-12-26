# Lost pipe wakeups on SMP

The previous kernel from the unmodified Node SDK at unkernel commit
`3ef745b6d1bbe3c0af1f96cb0ed5591bf7ea2d56` also hangs on macOS arm64.
With four CPUs, the Alpine image and the release bundle, repeated calls to
`vm.exec("sh", ["-c", "yes 0123456789abcde | head -c 1000000"])` in one VM
left head in writev on fd 1 and kwtty in ppoll with a null timeout.
Stopping and continuing the relay let the original call return all the bytes.

To reproduce the hang, use the Node SDK and the `unkernel.wasm` and
`alpine.erofs` files from `v0.3.0-261130-3ef745b`. To check the fix, use the
SDK at `a7fd3fa` and the files in `target/guest/v0.3.0-261222-a7fd3fa` after
`scripts/pack.sh`. Set `BUNDLE` and `ALPINE` to the absolute paths of the
respective files. Run this module in the SDK checkout with Node 24 and
`--experimental-wasm-jspi`.

```js
import { createKernel, loadKernelModule } from "./js/node.ts";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const kernel = await loadKernelModule(readFileSync(process.env.BUNDLE), { smp: true });
const vm = await createKernel({ kernel, distro: process.env.ALPINE, memoryMiB: 128, cpus: 4 });
try {
    for (let i = 0; i < 500; i++) {
        const r = await vm.exec("sh", ["-c", "yes 0123456789abcde | head -c 1000000"],
            { signal: AbortSignal.timeout(5000) });
        assert.equal(r.exitCode, 0);
        assert.ok(r.stdout === "0123456789abcde\n".repeat(62500));
    }
} finally {
    await vm.stop();
}
```

To stress the same path in pocketbox, repeat the following command with a
wall-clock limit on each invocation and check for exactly 1,000,000 bytes.

```sh
pocketbox exec --cpus 4 -- sh -c 'yes 0123456789abcde | head -c 1000000'
```

## Where the event goes missing

In Linux 7.3.4, `poll_schedule_timeout` in `fs/select.c` stores the sleeping
task state before checking `pwq->triggered`. The waker sets that flag before
checking task state. Without the store-to-load barriers both CPUs can see the
old values. The reader then sleeps and the writer sees no need to wake it.
The flag must also be cleared before the next scan of the file descriptors.

The old SMP module (SHA-256 beginning `c161c121f1fa`) has no
`atomic.fence` instructions. In `do_sys_poll` the state store at instruction
606 is followed by the flag load at 609 with only address calculation in
between. Inserting just the missing fence after 606 let the original SDK
complete 500 calls. This is a timing-sensitive test.

## Resolution

We now build [unkernel #411](https://github.com/pithings/unkernel/pull/411)
at `a7fd3fa4192e11c239b2aca9126d99271acd2cfb` with Binaryen 134.a.
Linux 7.3.8 contains 2,793 fences in this SMP build. Memory ordering is
handled upstream. The relay keeps its original unbounded poll and the
first command sees all requested CPUs via `kw.smp=boot`.

On the old build, restoring eight fences around poll and select let 500
calls complete. Running Binaryen 133's `--precompute` on that module removed
all eight and the hang returned on call 92. The optimizer reproducer below
uses Binaryen 133.

Save the following as `fence.wat` to check the optimizer independently.

```wat
(module
 (memory (import "env" "memory") i64 1 64 shared)
 (func (export "poll") (param $state i64) (param $triggered i64) (result i32)
  (i32.store (local.get $state) (i32.const 1))
  (atomic.fence)
  (i32.load (local.get $triggered))))
```

With wasm-opt 133, only the second output retains the fence.

```sh
wasm-opt fence.wat --enable-threads --enable-memory64 --emit-target-features -o input.wasm
wasm-opt input.wasm -g --memory64-lowering --table64-lowering -O2 -S -o before.wat
wasm-opt input.wasm -g --memory64-lowering --table64-lowering -O2 --skip-pass=precompute -S -o after.wat
diff -u before.wat after.wat
```

## Initial verification on macOS arm64

With the upstream SDK at `a7fd3fa`, four CPUs and the new kernel, 500
successive commands returned all the expected bytes in one VM. Each engine
also completed 500 separate four-CPU pocketbox invocations within the
five-second limit per invocation, with byte-for-byte output checks.
We checked eight parallel pipelines per VM at 1, 2, 4 and 8 CPUs on
both Hypervisor.framework and the JIT. Every pipeline produced the expected
SHA-256. A clean Linux arm64 rebuild produced the same bundle digest.

The baseline was Linux 7.3.4 with eight local fences. The first build used
Linux 7.3.8 with the upstream fix, the default fork policy and the older
kwbox. Both ran with four CPUs and 128 MiB.
These are medians over 12 pairs after a warm-up pair, alternating which
executable ran first. Boot and sort come from `bench --json`. The last
two times include starting the executable, booting the VM and exiting.

| Workload (ms) | Hypervisor before | Hypervisor after | JIT before | JIT after |
| --- | ---: | ---: | ---: | ---: |
| VM boot | 101.5 | 120.5 | 138.0 | 147.5 |
| Sort 50,000 lines | 39.0 | 40.0 | 130.0 | 130.5 |
| CLI with 1,000,000 output bytes | 130.0 | 148.9 | 178.0 | 199.7 |
| CLI running /bin/true 100 times | 190.4 | 206.0 | 211.1 | 226.7 |

We also timed requests to an already running `serve` process in two rounds,
each with ten VMs per build and engine. Each VM ran one warm-up per workload,
then 12 output requests and three requests spawning /bin/true 100 times each.
For 1 MB of output, median time rose 7–17% on the hypervisor and fell 22–26%
on the JIT. Spawning 100 processes took 24–33% longer on the hypervisor and
16–25% longer on the JIT. These comparisons cover the whole kernel upgrade.
They do not isolate the cost of fences.

## Process placement and boot readiness

The upstream scheduler patch `sched-fair-kw_fork_local-keep-a-fork-child-on-its-pa.patch`
defaults to keeping a child on its parent's CPU when the parent is the only
runnable task there. In a running four-CPU VM, changing only
`/sys/module/kernel/parameters/kw_fork_local` from 1 to 0 brought the median
context switch count for 200 sequential /bin/true invocations down from
1,221 to 829 on the hypervisor and 820 on the JIT. We read the difference
in `ctxt` from /proc/stat before and after the loop. Elapsed time fell from
143 to 112 ms and 113 to 94 ms respectively. The command line now selects
Linux's usual fork placement (`kw_fork_local=0`). The SMP kernel, fences and
number of CPUs are unchanged.

The guest runs many short commands during boot. The host also used to
sleep for 15 ms after a refused connection even if the guest started
listening during the sleep. We now build kwbox from the kernel checkout.
After listen succeeds, kwtty makes a nonblocking request to port 1022 on
the host. The host refuses this request as usual and wakes callers waiting
to retry. Counting notifications before connecting covers a notification
that arrives before a refusal. A retry must still establish a real connection
and the boot probe must still verify that all requested CPUs are online.
The existing retry interval covers older guests and missed notifications.

## Comparison after tuning

On the same macOS arm64 machine we ran 18 rounds per engine with four CPUs
and 128 MiB. Each round started one fresh `serve` process per build, rotating
and reversing the order. We excluded a warm-up round and one warm-up per
workload in each VM. Boot is the reported total. Other times include the
host request and response in an already running VM. The table shows
medians in milliseconds. It uses a fresh measurement of all three builds
because host load affects absolute times.

| Workload | 7.3.4 with local fences | Initial #411 | Tuned #411 |
| --- | ---: | ---: | ---: |
| Hypervisor boot | 121.0 | 122.0 | 113.5 |
| Hypervisor 100 sequential processes | 59.7 | 75.1 | 59.7 |
| Hypervisor 4 × 25 parallel processes | 25.7 | 22.1 | 25.6 |
| Hypervisor 1 MB pipe | 14.4 | 14.8 | 13.3 |
| JIT boot | 154.0 | 156.0 | 150.0 |
| JIT 100 sequential processes | 49.9 | 58.8 | 48.6 |
| JIT 4 × 25 parallel processes | 19.2 | 16.0 | 19.6 |
| JIT 1 MB pipe | 27.6 | 21.6 | 24.0 |

The process tests ran /bin/true in shell loops, three times per VM, and
the pipe test checked every byte five times per VM. The new placement
recovers sequential performance at the cost of the initial #411 build's
advantage on four concurrent loops. The boot gap between the older builds
was smaller in this run than in the initial comparison.

In a separate 24-pair test we gave both #411 hosts the same new bundle via
`--bundle`. Guest readiness time fell from 100 to 82.5 ms on the hypervisor
and from 147.5 to 139 ms on the JIT with notification handling. Module load
time differed by only 0.5 ms. This isolates the host change from the fork
policy and guest binaries. The 15 ms retry schedule makes the improvement
sensitive to when the server starts listening.

## Parallel forks and JIT output

Changing fork placement trades off parent/child locality against overlap.
We kept Linux's standard placement and looked at what each new child
costs the host. The VM used to send every new task through a single
spawner thread, wait for the thread creation result and set up a native
stack. With four concurrent fork loops this serialized part of each fork.

After a task returns, the VM can reuse its host thread. A parked task still
owns its stack. The idle list belongs to one VM, holds at most one thread
per configured CPU in total and closes on shutdown. Idle threads count
against the existing worker limit. New threads still go through the VM's
sandbox spawner. Each child gets a fresh Wasmtime store and instance.
In a 15-pair test of this change alone, the parallel workload fell from
25.0 to 23.3 ms on the hypervisor and 17.9 to 16.8 ms on the JIT. JIT pipe
timings were inconclusive in that test.

The 1 MB command also exercises BusyBox's per-byte path. Even reading
/dev/zero into head and discarding the result executed about 40 million
guest instructions. A separate JIT test with 48 samples per executable
measured 12.5 ms for this control and 25.7 ms for the full pipeline before
these changes. The final build measured 12.1 and 21.2 ms respectively.
The arm64 translator now reserves host x28 for the software TLB base and
loads each matching pair of tag and address offset with LDP. Read and
write entries remain separate. Guest x28 lives in the saved register
array. The server also hands valid UTF-8 buffers to the JSON response
without copying them. Scheduling affects output timing considerably,
so the full pipeline improvement cannot be attributed to LDP alone.

The table below compares the tuned #411 build immediately before worker
reuse with the final executable. We ran two sets of 20 paired rounds in
opposite starting orders on macOS arm64 (4 CPUs, 128 MiB). The workloads
and per-VM warm-ups match the preceding comparison. Each row reports
the median of 40 VM results and the number of pairs where the final
executable was faster.

| Workload | Before (ms) | After (ms) | Faster pairs |
| --- | ---: | ---: | ---: |
| Hypervisor boot | 108.0 | 92.0 | 32/40 |
| Hypervisor 100 sequential processes | 58.89 | 52.10 | 39/40 |
| Hypervisor 4 × 25 parallel processes | 26.09 | 23.40 | 39/40 |
| Hypervisor 1 MB pipe | 13.38 | 12.67 | 29/40 |
| JIT boot | 130.5 | 127.0 | 27/40 |
| JIT 100 sequential processes | 44.36 | 41.22 | 36/40 |
| JIT 4 × 25 parallel processes | 18.51 | 16.99 | 37/40 |
| JIT 1 MB pipe | 25.08 | 19.95 | 31/40 |

The median of the individual percentage improvements for JIT output was
7.9%. The 95th percentile of the per-VM measurements fell from 30.78 to
28.32 ms. In a separate long-lived VM for each engine, 500 byte-checked
1 MB outputs interleaved with 50 batches of 100 child processes completed
without timeouts. Both engines also passed the eight-pipeline checksum test
at 1, 2, 4 and 8 CPUs.

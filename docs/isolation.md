# Isolation

What keeps a guest in, and what does not. This comes from a review by the project itself in December 2026, not by an outside party. Do not take it as a promise that running hostile code is safe.

## What the guest reaches

The guest has its own Linux kernel, whose memory is a WebAssembly memory in the pocketbox process. Its programs run in an engine of ours (`crates/pocketbox-cpu`) or, elsewhere, in that of unkernel-rs. Programs for x86-64 and i386 run in the emulator in that kernel: it makes WebAssembly of them, which wasmtime compiles and holds as it does the kernel. From there the host is reached through:

- **Folders** given with `--mount`, and nothing else of the host's files. The server follows no links and opens every path from the folder it shares. `:ro` is enforced on the host's side.
- **Network** only with `--net` or `--allow-host`. Addresses of the host, its local network and other private ranges stay closed without `--allow-lan`. An allowed host needs a current DNS answer and the same name in TLS or HTTP.
- **Disks**, which are files the guest reads and writes only as blocks.
- **Output**, which goes to the terminal.

## What stays open

- **What you mount, the guest can change.** Programs of the host that later run files from there (Git hooks, build scripts, editor settings) run what the guest wrote. Look at the changes first, or mount a copy.
- Guests cannot make links in a folder that lead out of it, but those that were there before stay, and programs of the host follow them.
- A terminal gets the guest's output as it is, with its control sequences.
- An allowed host is a way out for data. The names in TLS and HTTP are what the guest claims, so where one address serves many sites, as with a CDN, the others there may be reached as well.
- The public address of the host itself is not a private one.
- A box from elsewhere is opened without a file it could name on the host, and with no host it wants to connect to before that was allowed on this computer. It does see the current folder at `/work`, and can change it unless `--read-only` or `--no-work` is given. A box in that folder is a file like any other there: the guest can destroy it, but not give it more hosts.
- While a box runs, pocketbox listens on a port of 127.0.0.1 for commands to it. To be let in one has to know a secret from a file in the data directory that only its user can read; it is new at every start and never sent. A guest that may connect to 127.0.0.1 gets to the port, but does not have the secret.
- Everything in a box is in its file as it is, logins too, and what was deleted is still there in older snapshots. The file is for its user only, not encrypted, and so is every copy.
- The file of a paused box has the memory of its Linux too: keys given for one run, what was typed, what programs had read. Whoever made such a file decides what runs when it goes on. What that reaches is decided on this computer, as for any box: the hosts and ports have to be allowed, and of the host's files there is only the folder given to `resume`.
- `--private` keeps logins out of the state file, not from the guest: every program in it can read them, and send them to an allowed host. On the host they are in a file that only its user can read, not encrypted.
- A guest can use the CPUs and the memory it was given in full, and fill the host's disk through a folder that can be written.
- An executable made with `pocketbox pack` is a program like any other: whoever made it decides what it does on the host. The isolation holds for what runs in the guest.

## What differs by host

The engine keeps the guest in the same way everywhere. What is around the process does not:

- **The outer sandbox is Linux only.** `--sandbox` puts Landlock and `PR_SET_NO_NEW_PRIVS` around pocketbox itself, so that it reaches no more of the host than it needs. Windows and macOS have nothing of the kind, and a run there says so. It stands behind the engine, not in front of it: the guest is held as it is held anywhere, but a defect in the engine reaches further where it is missing.
- **A shared folder is held open on Linux and macOS, and opened again for each piece of work on Windows.** A handle that stays open there would stop the folder being renamed or deleted, so the server does without one. The folder a box was given can be moved or replaced while the box runs, and what it works on from then on is whatever has that path by that time.
- **A box in use is closed to every program on Windows, and only to other pocketboxes elsewhere.** The lock is on the file of the box, and Windows holds every program to it, so copying or reading a box that runs fails there outright. On Linux and macOS it is a word among pocketboxes, and a copy taken while a box runs is made: what comes out is a file caught halfway through being written.

## What was not looked at

- Side channels such as Spectre, between the guest and the process around it
- The options that open or replace TLS (`--mitm-tls`, `--vmi-tls`, secret injection), snapshots, `--publish` and the server for other programs (`mcp`)
- wasmtime, Hypervisor.framework and the other libraries
- The guest's kernel: a guest's root user is not kept from anything in the guest

A defect in the engine is the likeliest way out, as it makes machine code from what the guest chooses. All of the guest's memory accesses are checked against its memory, and instructions the engine does not know are never passed to the processor; a test tries every form.

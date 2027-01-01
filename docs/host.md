# The system it runs on

pocketbox has to behave the same on every host. What differs between them is in one crate, `crates/pocketbox-host`, and the rest does not know on which system it is. `scripts/check-host.sh` fails where something else asks; it is part of `scripts/check.sh` and of the CI.

A difference that is dealt with where it was met is met again elsewhere. Before this crate, two functions put a file in the place of another, with different patience for what Windows holds, and a third place had none. Whether a box runs was asked over TCP, which most systems answer at once where nobody listens; Windows takes two seconds, and one computer never answered.

## What is where

| | |
|---|---|
| `lib.rs` | `Driver`: locks and connections, where a test has to be able to put another one in the place of the system |
| `files.rs`, `places.rs`, `terminal.rs` | functions for the rest, and what they mean |
| `unix.rs`, `windows.rs` | the same functions for each system, of which the compiler takes one file |
| `contract.rs` | what all systems have to do, as tests |
| `fake.rs` | a driver that does what a system does only now and then |

`terminal.rs` is for the command only. The library must not use it: the terminal, the signals and the end of the process belong to the program it is in.

Three others know the system: `pocketbox-cpu` and the vendored VM library, which are made of what one processor and system can do, and build scripts, which tell the linker. Tests may look at what only one system has, such as the mode of a file.

## Rules

- **It says what it found, and not what follows.** `lock` says that another handle has the file. That a box runs is for `boxes` to say.
- **"There is none" is a value, and "it could not be found out" an error.** Never make one of the other: who takes silence for absence starts a second one, or says that a box is not yours when it only was slow.
- **What is different is said in the contract,** if it cannot be made the same. Windows keeps everybody from a locked file, and elsewhere the lock is only for those who ask, so nobody may count on either.
- **Waiting is no answer.** More time, or another try, is right where something is known to go away by itself, like the handle of a scanner. Say what it is. Otherwise find what can be known at once.

## Whether a box runs

Who has the lock on its file has the box, and the system takes the lock from a process that ends, however it does. So `Free::take` in `qcow2.rs` is what says whether there is anybody to ask, and `ask` in `control.rs`, through which all go who want something of a run, begins with it. Only then does it connect. A run that was killed leaves the file that says where to ask; the next one to get the lock deletes it.

- To look takes the lock for a moment. So who opens a box tries it for 200 ms before it says that it is in use (`GLANCE`). `pocketbox open` therefore asks for a run first: otherwise each command for a box that runs would wait that long.
- On Unix the lock is that of the open file, which a child has too if it was made with `fork` and did not start another program. A program that has the library and does that keeps its boxes in use until the child ends. Children started in the usual way do not get the file.

## To add something

1. Say in `files.rs`, `places.rs` or `terminal.rs` what is needed and what it means, in words that are true on all systems. If it cannot be said so, it is not the right function yet.
2. Write it in `unix.rs` and in `windows.rs`. If one has nothing to do, that is written there, too.
3. Add to `contract.rs` what all have to do, also at the edges: nothing there, the end of a file, a process that was killed. `tests/contract.rs` runs it on the system at hand. A new file in `tests/` has to be named in `check.sh` and in `ci.yml`, or it does not run there.
4. If the system does it only now and then, let `fake.rs` do it always, and test with that what those above make of it.

The CI has Windows and Linux. What is for macOS runs only where somebody calls `scripts/check.sh` on a Mac.

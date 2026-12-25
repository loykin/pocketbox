//! Answers `clock_gettime` without the guest's kernel. Programs expect that of a vDSO, which this
//! kernel has none of, and some read the clock more often than they make all other system calls.

use super::{Mem, PTE_R, PTE_W};
use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub const CLOCK_GETTIME: u64 = 113;
const SECOND: u64 = 1_000_000_000;

/// Time as the counter has it that a guest on the hypervisor reads.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn ticks_ns() -> u64 {
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
    }
    unsafe { mach_absolute_time() }.wrapping_mul(125) / 3
}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn ticks_ns() -> u64 {
    same_moment().0.elapsed().as_nanos() as u64
}

/// One moment on both clocks: they run evenly.
pub fn same_moment() -> (Instant, u64) {
    static SAME: OnceLock<(Instant, u64)> = OnceLock::new();
    *SAME.get_or_init(|| {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return (Instant::now(), 0);
        }
        loop {
            let ticks = ticks_ns();
            let now = Instant::now();
            if ticks_ns() == ticks {
                return (now, ticks);
            }
        }
    })
}

/// What a task knows of a clock of its: the VM's clock less a constant, which can differ between
/// time namespaces. It is learned from the kernel's own answers, and trusted once two agree.
#[derive(Clone, Copy)]
struct Clock {
    seen: Option<u64>,
    base: Option<u64>,
}
/// A question on its way through the kernel.
#[derive(Clone, Copy)]
struct Asked {
    clock: usize,
    /// Where the kernel is about to put the time.
    at: u64,
    /// The VM's clock when the kernel first read it after that.
    read: u64,
}
const UNKNOWN: [Clock; 2] = [Clock {
    seen: None,
    base: None,
}; 2];
// Every guest task is a thread.
thread_local! {
    static CLOCKS: Cell<[Clock; 2]> = const { Cell::new(UNKNOWN) };
    static LEARNED_IN: Cell<u64> = const { Cell::new(0) };
    static ASKED: Cell<Option<Asked>> = const { Cell::new(None) };
}
/// The kernel's clocks were set or are being adjusted, so they are no longer a constant away.
static ADJUSTED: AtomicBool = AtomicBool::new(false);
/// Counts the times a kernel may have set its clock by the host's.
static SETS: AtomicU64 = AtomicU64::new(0);

/// The kernel read the host's time of day: at boot and after a snapshot, to set its own, when no
/// task is in user mode.
pub fn time_of_day_read() {
    SETS.fetch_add(1, Ordering::SeqCst);
}

/// The kernel read the VM's clock on this thread.
pub fn clock_read(ns: u64) {
    if let Some(mut a) = ASKED.get()
        && a.read == 0
    {
        a.read = ns;
        ASKED.set(Some(a));
    }
}

/// What this task has to subtract from the VM's clock. To be called before it runs again after a
/// system call.
pub fn bases(mem: &Mem) -> [Option<u64>; 2] {
    let sets = SETS.load(Ordering::SeqCst);
    if LEARNED_IN.replace(sets) != sets {
        CLOCKS.set(UNKNOWN);
        ASKED.set(None);
    }
    if let Some(a) = ASKED.take()
        && a.read != 0
        && a.at & 0xfff <= 0xff0
        && let Some(page) = mem.walk(a.at, PTE_R)
    {
        let at = page + (a.at & 0xfff);
        let told = mem
            .r64(at)
            .wrapping_mul(SECOND)
            .wrapping_add(mem.r64(at + 8));
        let base = Some(a.read.wrapping_sub(told));
        let mut clocks = CLOCKS.get();
        let c = &mut clocks[a.clock];
        if c.seen == base {
            c.base = base;
        }
        c.seen = base;
        CLOCKS.set(clocks);
    }
    if ADJUSTED.load(Ordering::SeqCst) {
        return [None; 2];
    }
    CLOCKS.get().map(|c| c.base)
}

/// The guest is about to make a system call.
pub fn system_call(x: &[u64]) {
    match x[8] {
        CLOCK_GETTIME if x[0] <= 1 && CLOCKS.get()[x[0] as usize].base.is_none() => {
            ASKED.set(Some(Asked {
                clock: x[0] as usize,
                at: super::untag(x[1]),
                read: 0,
            }))
        }
        call => system_call_passed(call),
    }
}

/// As `system_call` for one that was only noticed later. `call` may also be what x8 happened to
/// be when something else took the task to the kernel; then this costs time, but is not wrong.
pub fn system_call_passed(call: u64) {
    match call {
        // clock_settime, settimeofday, adjtimex, clock_adjtime
        112 | 170 | 171 | 266 if !ADJUSTED.swap(true, Ordering::SeqCst) => super::hv::stop_all(),
        // unshare, execve, setns, execveat: may enter a time namespace
        97 | 221 | 268 | 281 => CLOCKS.set(UNKNOWN),
        _ => {}
    }
}

/// Makes the system call `clock_gettime` for translated code. `ahead` is what to add to `ticks_ns`
/// for the VM's clock. Returns what that is now, or None: the kernel has to do it.
pub fn gettime(mem: &Mem, x: &[u64], ahead: u64, bases: &[Option<u64>; 2]) -> Option<u64> {
    let base = (*bases.get(usize::try_from(x[0]).ok()?)?)?;
    // Another CPU may have set the clock since.
    if ADJUSTED.load(Ordering::SeqCst) || x[1] & 0xfff > 0xff0 {
        return None;
    }
    let page = mem.walk(x[1], PTE_W)?;
    let now = ticks_ns().wrapping_add(ahead);
    let ns = now.wrapping_sub(base);
    let at = page + (x[1] & 0xfff);
    mem.w64(at, ns / SECOND);
    mem.w64(at + 8, ns % SECOND);
    Some(now)
}

//! Runs the guest's user code on a virtual CPU of the Mac's own hypervisor instead of
//! translating it. Used beside the JIT unless `POCKETBOX_HV=0`; the JIT takes over wherever this is
//! not to be had: the executable has to be signed with `com.apple.security.hypervisor`.
//!
//! The kernel stays where it is; only EL0 code runs here. A little code at EL1 (`pocketbox_hv_code`)
//! loads the registers from a [`Context`], drops to EL0, and at every exception stores them back
//! and calls the host. The kernel's page tables have a format of their own, so the CPU walks a
//! copy in its format (`Guest::fill`), filled on faults and dropped when the kernel flushes.
//! Stage 2 holds nothing but the memory of this process's VMs and that code and those tables.
//!
//! A virtual CPU belongs to the thread that made it, and every guest task is a thread, so each
//! has its own. A guest CPU's tables have an ASID of their own, so any of them can walk them.

use super::{Mem, PTE_R, PTE_W, PTE_X};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock, Weak};

type Ret = i32;

#[repr(C)]
struct Exit {
    reason: u32,
    syndrome: u64,
    va: u64,
    pa: u64,
}
const EXIT_CANCELED: u32 = 0;
const EXIT_EXCEPTION: u32 = 1;
const EXIT_VTIMER: u32 = 2;

const REG_X0: u32 = 0;
const REG_PC: u32 = 31;
const REG_CPSR: u32 = 34;
const SCTLR_EL1: u16 = 0xc080;
const CPACR_EL1: u16 = 0xc082;
const TTBR0_EL1: u16 = 0xc100;
const TTBR1_EL1: u16 = 0xc101;
const TCR_EL1: u16 = 0xc102;
const MAIR_EL1: u16 = 0xc510;
const VBAR_EL1: u16 = 0xc600;
const CNTKCTL_EL1: u16 = 0xc708;
const CNTV_CTL_EL0: u16 = 0xdf19;
const CNTV_CVAL_EL0: u16 = 0xdf1a;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_config_create() -> *mut libc::c_void;
    fn hv_vm_config_set_ipa_size(config: *mut libc::c_void, bits: u32) -> Ret;
    fn hv_vm_create(config: *mut libc::c_void) -> Ret;
    fn hv_vm_map(at: *mut u8, ipa: u64, len: usize, flags: u64) -> Ret;
    fn hv_vm_unmap(ipa: u64, len: usize) -> Ret;
    fn hv_vcpu_create(id: *mut u64, exit: *mut *const Exit, config: *mut libc::c_void) -> Ret;
    fn hv_vcpu_destroy(id: u64) -> Ret;
    fn hv_vcpu_run(id: u64) -> Ret;
    fn hv_vcpus_exit(ids: *const u64, count: u32) -> Ret;
    fn hv_vcpu_set_reg(id: u64, reg: u32, value: u64) -> Ret;
    fn hv_vcpu_set_sys_reg(id: u64, reg: u16, value: u64) -> Ret;
    fn hv_vcpu_set_pending_interrupt(id: u64, kind: u32, pending: bool) -> Ret;
    fn hv_vcpu_set_vtimer_mask(id: u64, masked: bool) -> Ret;
    fn hv_vcpu_set_vtimer_offset(id: u64, offset: u64) -> Ret;
    fn mach_absolute_time() -> u64;
    static pocketbox_hv_code: u8;
    static pocketbox_hv_enter: u8;
    static pocketbox_hv_code_end: u8;
}

const HOST_PAGE: usize = 16 << 10;
/// EL1 sees every intermediate physical address here.
const LINEAR: u64 = 0xffff_ff80_0000_0000;

/// What the EL1 code loads and stores; the front is the kernel's `struct kw_regs`.
#[repr(C, align(16))]
pub struct Context {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub spsr: u32,
    pub fpcr: u32,
    pub fpsr: u32,
    pad: u32,
    pub tpidr: u64,
    pub v: [[u64; 2]; 32],
    esr: u64,
    far: u64,
    irq: u64,
    ttbr0: u64,
    /// `FLUSH`, `FLUSH_CODE`, `FLUSH_PAGE`: to be done before EL0 runs again.
    todo: u64,
    /// The first `count` are to be dropped from the TLB.
    count: u64,
    pages: [u64; PAGES],
    /// What to add to the counter in nanoseconds for CLOCK_REALTIME and CLOCK_MONOTONIC, and
    /// whether that is known.
    clock: [[u64; 2]; 2],
    /// The counter in nanoseconds when it last told the time.
    told: u64,
}
const FLUSH: u64 = 1;
const FLUSH_CODE: u64 = 2;
const PAGES: usize = 32;

impl Context {
    fn drop_page(&mut self, va: u64) {
        if self.count as usize == PAGES {
            self.todo |= FLUSH;
        } else {
            self.pages[self.count as usize] = va << 16 >> 28;
            self.count += 1;
        }
    }
}

// The vectors, then the way in with x0 = the context. SP_EL1 is the context too.
std::arch::global_asm!(
    ".p2align 11",
    ".globl _pocketbox_hv_code",
    "_pocketbox_hv_code:",
    ".rept 8", // from EL1: a bug here
    "hvc #2",
    ".p2align 7",
    ".endr",
    "stp x0, x1, [sp]", // synchronous, from EL0
    "mrs x0, esr_el1",
    "lsr x0, x0, #26",
    "cmp x0, #0x15",
    "b.eq 5f",
    "6:",
    "mov x0, #0",
    "b 1f",
    ".p2align 7",
    "stp x0, x1, [sp]", // IRQ, from EL0
    "mov x0, #1",
    "b 1f",
    ".p2align 7",
    ".rept 6",
    "hvc #2",
    ".p2align 7",
    ".endr",
    ".globl _pocketbox_hv_enter",
    "_pocketbox_hv_enter:",
    "mov sp, x0",
    "ldr x1, [sp, #{ttbr0}]",
    "msr ttbr0_el1, x1",
    "dsb ishst",
    "isb",
    "ldr x2, [sp, #{todo}]",
    "ldr x4, [sp, #{count}]",
    "orr x3, x2, x4",
    "cbz x3, 2f",
    "and x3, x1, #0xffff000000000000",
    "tbz x2, #0, 3f",
    "tlbi aside1is, x3",
    "3:",
    "tbz x2, #1, 3f",
    "ic ialluis",
    "3:",
    "add x5, sp, #{pages}",
    "4:",
    "cbz x4, 3f",
    "ldr x6, [x5], #8",
    "orr x6, x6, x3",
    "tlbi vae1is, x6",
    "sub x4, x4, #1",
    "b 4b",
    "3:",
    "dsb ish",
    "isb",
    "str xzr, [sp, #{todo}]",
    "str xzr, [sp, #{count}]",
    "2:",
    "ldr x0, [sp, #248]",
    "ldr x1, [sp, #256]",
    "ldr w2, [sp, #264]",
    "ldr w3, [sp, #268]",
    "ldr w4, [sp, #272]",
    "ldr x5, [sp, #280]",
    "msr sp_el0, x0",
    "msr elr_el1, x1",
    "msr spsr_el1, x2",
    "msr fpcr, x3",
    "msr fpsr, x4",
    "msr tpidr_el0, x5",
    "ldp q0, q1, [sp, #288]",
    "ldp q2, q3, [sp, #320]",
    "ldp q4, q5, [sp, #352]",
    "ldp q6, q7, [sp, #384]",
    "ldp q8, q9, [sp, #416]",
    "ldp q10, q11, [sp, #448]",
    "ldp q12, q13, [sp, #480]",
    "ldp q14, q15, [sp, #512]",
    "ldp q16, q17, [sp, #544]",
    "ldp q18, q19, [sp, #576]",
    "ldp q20, q21, [sp, #608]",
    "ldp q22, q23, [sp, #640]",
    "ldp q24, q25, [sp, #672]",
    "ldp q26, q27, [sp, #704]",
    "ldp q28, q29, [sp, #736]",
    "ldp q30, q31, [sp, #768]",
    "ldp x2, x3, [sp, #16]",
    "ldp x4, x5, [sp, #32]",
    "ldp x6, x7, [sp, #48]",
    "ldp x8, x9, [sp, #64]",
    "ldp x10, x11, [sp, #80]",
    "ldp x12, x13, [sp, #96]",
    "ldp x14, x15, [sp, #112]",
    "ldp x16, x17, [sp, #128]",
    "ldp x18, x19, [sp, #144]",
    "ldp x20, x21, [sp, #160]",
    "ldp x22, x23, [sp, #176]",
    "ldp x24, x25, [sp, #192]",
    "ldp x26, x27, [sp, #208]",
    "ldp x28, x29, [sp, #224]",
    "ldr x30, [sp, #240]",
    "ldp x0, x1, [sp]",
    "eret",
    // clock_gettime of these two clocks, which programs expect of a vDSO, not of a system call
    "5:",
    "cmp x8, #113",
    "b.ne 6b",
    "ldr x0, [sp]",
    "cmp x0, #1",
    "b.hi 6b",
    "add x0, sp, x0, lsl #4",
    "ldr x0, [x0, #{clock} + 8]",
    "cbz x0, 6b",
    "ldr x1, [sp, #8]",
    "and x0, x1, #0xfff",
    "cmp x0, #0xff0",
    "b.hi 6b",
    "at s1e0w, x1", // the kernel takes the fault
    "isb",
    "mrs x0, par_el1",
    "tbnz x0, #0, 6b",
    "stp x2, x3, [sp, #16]",
    "mrs x0, cntvct_el0",
    "mov x2, #125",
    "mul x0, x0, x2",
    "mov x2, #3",
    "udiv x0, x0, x2",
    "str x0, [sp, #{told}]",
    "ldr x2, [sp]",
    "add x2, sp, x2, lsl #4",
    "ldr x2, [x2, #{clock}]",
    "add x0, x0, x2",
    "mov x2, #0xca00",
    "movk x2, #0x3b9a, lsl #16",
    "udiv x3, x0, x2",
    "msub x0, x3, x2, x0",
    "sttr x3, [x1]",
    "sttr x0, [x1, #8]",
    "ldp x2, x3, [sp, #16]",
    "ldr x1, [sp, #8]",
    "mov x0, #0",
    "eret",
    // The way out
    "1:",
    "str x0, [sp, #{irq}]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x19, [sp, #144]",
    "stp x20, x21, [sp, #160]",
    "stp x22, x23, [sp, #176]",
    "stp x24, x25, [sp, #192]",
    "stp x26, x27, [sp, #208]",
    "stp x28, x29, [sp, #224]",
    "str x30, [sp, #240]",
    "stp q0, q1, [sp, #288]",
    "stp q2, q3, [sp, #320]",
    "stp q4, q5, [sp, #352]",
    "stp q6, q7, [sp, #384]",
    "stp q8, q9, [sp, #416]",
    "stp q10, q11, [sp, #448]",
    "stp q12, q13, [sp, #480]",
    "stp q14, q15, [sp, #512]",
    "stp q16, q17, [sp, #544]",
    "stp q18, q19, [sp, #576]",
    "stp q20, q21, [sp, #608]",
    "stp q22, q23, [sp, #640]",
    "stp q24, q25, [sp, #672]",
    "stp q26, q27, [sp, #704]",
    "stp q28, q29, [sp, #736]",
    "stp q30, q31, [sp, #768]",
    "mrs x0, sp_el0",
    "mrs x1, elr_el1",
    "mrs x2, spsr_el1",
    "mrs x3, fpcr",
    "mrs x4, fpsr",
    "mrs x5, tpidr_el0",
    "str x0, [sp, #248]",
    "str x1, [sp, #256]",
    "str w2, [sp, #264]",
    "str w3, [sp, #268]",
    "str w4, [sp, #272]",
    "str x5, [sp, #280]",
    "mrs x0, esr_el1",
    "mrs x1, far_el1",
    "str x0, [sp, #{esr}]",
    "str x1, [sp, #{far}]",
    "hvc #1",
    ".globl _pocketbox_hv_code_end",
    "_pocketbox_hv_code_end:",
    ttbr0 = const offset_of!(Context, ttbr0),
    todo = const offset_of!(Context, todo),
    count = const offset_of!(Context, count),
    pages = const offset_of!(Context, pages),
    clock = const offset_of!(Context, clock),
    told = const offset_of!(Context, told),
    irq = const offset_of!(Context, irq),
    esr = const offset_of!(Context, esr),
    far = const offset_of!(Context, far),
);

/// Host memory of whole host pages, zeroed.
struct Pages {
    at: *mut u8,
    len: usize,
}
impl Pages {
    fn new(len: usize) -> Option<Self> {
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        (at != libc::MAP_FAILED).then(|| Self { at: at.cast(), len })
    }
}
impl Drop for Pages {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.at.cast(), self.len) };
    }
}

/// Stage 2 of the one VM a process can have.
struct Space {
    /// Taken ranges, in order.
    taken: Vec<(u64, u64)>,
    /// VM memories by host address: where they are, and how many guest CPUs use them.
    memories: HashMap<usize, (u64, usize, usize)>,
    asids: Vec<u16>,
}
/// What the linear map of EL1 covers.
const SPACE: u64 = 512 << 30;

impl Space {
    fn map(&mut self, at: *mut u8, len: usize) -> Option<u64> {
        let mut ipa = 1u64 << 30;
        let mut i = 0;
        for &(start, end) in &self.taken {
            if start.saturating_sub(ipa) >= len as u64 {
                break;
            }
            ipa = end;
            i += 1;
        }
        // SAFETY: the caller owns the range, and unmaps it before it goes.
        if ipa + len as u64 > SPACE || unsafe { hv_vm_map(at, ipa, len, 7) } != 0 {
            return None;
        }
        self.taken.insert(i, (ipa, ipa + len as u64));
        Some(ipa)
    }
    fn unmap(&mut self, ipa: u64, len: usize) {
        unsafe { hv_vm_unmap(ipa, len) };
        self.taken.retain(|t| t.0 != ipa);
    }
}

struct Machine {
    space: Mutex<Space>,
    /// Where the EL1 code and its table are.
    code: u64,
    enter: u64,
    table: u64,
}

fn machine() -> Option<&'static Machine> {
    static ONE: OnceLock<Option<Machine>> = OnceLock::new();
    ONE.get_or_init(|| {
        let asked = std::env::var_os("POCKETBOX_HV");
        if asked.as_ref().is_some_and(|v| v == "0") {
            return None;
        }
        // SAFETY: plain calls; the pages stay for the life of the process.
        unsafe {
            let config = hv_vm_config_create();
            hv_vm_config_set_ipa_size(config, 40);
            let r = hv_vm_create(config);
            if r != 0 {
                if asked.is_some() {
                    eprintln!("pocketbox: no hypervisor ({r:#x}), the JIT runs the guest");
                }
                return None;
            }
            let mut space = Space {
                taken: Vec::new(),
                memories: HashMap::new(),
                asids: (1..=u16::MAX).rev().collect(),
            };
            let pages = Pages::new(2 * HOST_PAGE)?;
            let start = &raw const pocketbox_hv_code;
            let len = (&raw const pocketbox_hv_code_end).offset_from_unsigned(start);
            assert!(len < HOST_PAGE);
            std::ptr::copy_nonoverlapping(start, pages.at, len);
            let table = pages.at.add(HOST_PAGE).cast::<u64>();
            for i in 0..512u64 {
                // 1 GiB blocks: AF, inner shareable, EL1 only
                table
                    .add(i as usize)
                    .write(i << 30 | 1 << 54 | 1 << 10 | 3 << 8 | 1);
            }
            let ipa = space.map(pages.at, pages.len)?;
            std::mem::forget(pages);
            Some(Machine {
                space: Mutex::new(space),
                code: LINEAR + ipa,
                enter: LINEAR
                    + ipa
                    + (&raw const pocketbox_hv_enter).offset_from_unsigned(start) as u64,
                table: ipa + HOST_PAGE as u64,
            })
        }
    })
    .as_ref()
}

/// This thread's virtual CPU.
struct Vcpu {
    id: u64,
    exit: *const Exit,
    timer_masked: bool,
}

impl Vcpu {
    fn new(m: &Machine) -> Option<Self> {
        let (mut id, mut exit) = (0, std::ptr::null());
        // SAFETY: plain calls on a CPU this thread makes.
        unsafe {
            if hv_vcpu_create(&mut id, &mut exit, std::ptr::null_mut()) != 0 {
                return None;
            }
            const TCR: u64 = 16 // 48 bits below, walked from level 0
                | 1 << 8 | 1 << 10 | 3 << 12 // write-back, inner shareable, 4 KiB
                | 25 << 16 | 1 << 24 | 1 << 26 | 3 << 28 | 2 << 30 // above: 39 bits
                | 2 << 32 // 40-bit addresses
                | 1 << 36 // 16-bit ASIDs
                | 1 << 37; // EL0's top byte is ignored
            // RES1, SPAN, nTWE, DZE, UCI, I, SA0, SA, C, M. Clear: UCT, nTWI, the PAC enables.
            const SCTLR: u64 = 0x30d0_0800 | 1 << 26 | 1 << 18 | 1 << 14 | 1 << 12 | 0x1d;
            for (reg, value) in [
                (MAIR_EL1, 0xff),
                (TCR_EL1, TCR),
                (TTBR0_EL1, 0),
                (TTBR1_EL1, m.table),
                (VBAR_EL1, m.code),
                (CPACR_EL1, 3 << 20),
                // EL0's counter reads go to the emulator, whose clock counts instructions.
                (CNTKCTL_EL1, 0),
                (SCTLR_EL1, SCTLR),
                (CNTV_CTL_EL0, 1),
                (CNTV_CVAL_EL0, u64::MAX),
            ] {
                assert_eq!(hv_vcpu_set_sys_reg(id, reg, value), 0, "{reg:#x}");
            }
            hv_vcpu_set_vtimer_offset(id, 0);
        }
        VCPUS.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            id,
            exit,
            timer_masked: false,
        })
    }
}
impl Drop for Vcpu {
    fn drop(&mut self) {
        unsafe { hv_vcpu_destroy(self.id) };
        VCPUS.fetch_sub(1, Ordering::Relaxed);
    }
}

thread_local! {
    static VCPU: RefCell<Option<Vcpu>> = const { RefCell::new(None) };
}

/// Time as the counter has it.
pub fn ticks_ns() -> u64 {
    unsafe { mach_absolute_time() }.wrapping_mul(125) / 3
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
thread_local! {
    static CLOCKS: Cell<[Clock; 2]> = const { Cell::new(UNKNOWN) };
    static LEARNED_IN: Cell<u64> = const { Cell::new(0) };
    static ASKED: Cell<Option<Asked>> = const { Cell::new(None) };
}
/// The kernel's clocks were set or are being adjusted, so they are no longer a constant away.
static ADJUSTED: AtomicBool = AtomicBool::new(false);
/// Counts the times a kernel may have set its clock by the host's.
static SETS: AtomicU64 = AtomicU64::new(0);
static KICKS: Mutex<Vec<Weak<Kick>>> = Mutex::new(Vec::new());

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

/// What this task has to subtract from the VM's clock.
fn clock_bases(mem: &Mem) -> [Option<u64>; 2] {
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
            .wrapping_mul(1_000_000_000)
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
fn system_call(x: &[u64; 31]) {
    match x[8] {
        113 if x[0] <= 1 && CLOCKS.get()[x[0] as usize].base.is_none() => ASKED.set(Some(Asked {
            clock: x[0] as usize,
            at: super::untag(x[1]),
            read: 0,
        })),
        // clock_settime, settimeofday, adjtimex, clock_adjtime
        112 | 170 | 171 | 266 if !ADJUSTED.swap(true, Ordering::SeqCst) => {
            for kick in KICKS.lock().unwrap().iter().filter_map(Weak::upgrade) {
                kick.stop();
            }
        }
        // unshare, execve, setns, execveat: may enter a time namespace
        97 | 221 | 268 | 281 => CLOCKS.set(UNKNOWN),
        _ => {}
    }
}

/// Virtual CPUs there are; the system allows 64 to a process.
static VCPUS: AtomicU64 = AtomicU64::new(0);
/// So many may stay with threads that sleep; the rest is for those that run.
const KEPT: u64 = 40;

/// This thread's task is about to sleep. Making another virtual CPU takes some 20 us.
pub fn rest() {
    if VCPUS.load(Ordering::Relaxed) > KEPT {
        VCPU.with_borrow_mut(|vcpu| *vcpu = None);
    }
}

/// Lets other threads interrupt a guest CPU.
#[derive(Default)]
pub struct Kick {
    /// The virtual CPU it runs on plus one, or 0.
    running: AtomicU64,
    irq: AtomicPtr<u32>,
    stop: AtomicBool,
}
impl Kick {
    /// Gets the CPU out of user mode, where time goes on, to see that the VM is paused.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let id = self.running.load(Ordering::SeqCst);
        if id != 0 {
            unsafe { hv_vcpus_exit(&(id - 1), 1) };
        }
    }

    /// To be called after an interrupt was made pending: the guest does not poll here.
    pub fn check(&self) {
        fence(Ordering::SeqCst);
        let id = self.running.load(Ordering::SeqCst);
        if id == 0 {
            return;
        }
        let irq = self.irq.load(Ordering::SeqCst);
        // SAFETY: the word is in the VM's memory, which outlives the threads that call this.
        if !irq.is_null() && unsafe { irq.read_volatile() } != 0 {
            unsafe { hv_vcpus_exit(&(id - 1), 1) };
        }
    }
}

const TABLES: usize = 4096;
const REGION: usize = HOST_PAGE + 4096 * TABLES;

pub enum Stopped {
    /// An interrupt is pending or the time is over.
    Rest,
    /// The emulator has to run the instruction at pc.
    One,
    /// A store-exclusive hit a page not writable yet.
    Exclusive,
}

/// One guest CPU's context and page tables.
pub struct Guest {
    machine: &'static Machine,
    region: Pages,
    ipa: u64,
    asid: u16,
    memory: Option<(usize, u64)>,
    /// Tables in use, the root first.
    used: usize,
    pub exits: u64,
    pub faults: u64,
}

impl Guest {
    pub fn new(kick: &Arc<Kick>) -> Option<Self> {
        let machine = machine()?;
        let mut kicks = KICKS.lock().unwrap();
        kicks.retain(|k| k.strong_count() > 0);
        kicks.push(Arc::downgrade(kick));
        drop(kicks);
        let region = Pages::new(REGION)?;
        let mut space = machine.space.lock().unwrap();
        let ipa = space.map(region.at, region.len)?;
        let asid = space.asids.pop()?;
        drop(space);
        let mut g = Self {
            machine,
            region,
            ipa,
            asid,
            memory: None,
            used: 1,
            exits: 0,
            faults: 0,
        };
        let root = ipa + HOST_PAGE as u64;
        let c = g.context();
        c.ttbr0 = root | (asid as u64) << 48;
        c.todo = FLUSH | FLUSH_CODE;
        Some(g)
    }

    pub fn context(&mut self) -> &mut Context {
        // SAFETY: the region starts with it; only the virtual CPU that `run` waits for writes it.
        unsafe { &mut *self.region.at.cast() }
    }
    fn table(&mut self, i: usize) -> *mut u64 {
        assert!(i < TABLES);
        unsafe { self.region.at.add(HOST_PAGE + 4096 * i).cast() }
    }
    fn table_at(&mut self, desc: u64) -> usize {
        ((desc & 0xffff_ffff_f000) - self.ipa) as usize / 4096 - HOST_PAGE / 4096
    }

    pub fn flush_all(&mut self) {
        if self.used > 1 || unsafe { self.table(0).cast::<[u64; 512]>().read() } != [0; 512] {
            let n = self.used;
            unsafe { std::ptr::write_bytes(self.table(0), 0, 512 * n) };
            self.used = 1;
            self.context().todo |= FLUSH;
        }
    }

    pub fn flush_page(&mut self, va: u64) {
        let mut t = 0;
        for level in (1..4).rev() {
            let d = unsafe { self.table(t).add(index(va, level)).read() };
            if d == 0 {
                return;
            }
            t = self.table_at(d);
        }
        let e = unsafe { self.table(t).add(index(va, 0)) };
        if unsafe { e.read() } != 0 {
            unsafe { e.write(0) };
            self.context().drop_page(va);
        }
    }

    /// Where the VM's memory is in stage 2.
    fn memory(&mut self, mem: &Mem) -> Option<u64> {
        let at = mem.base as usize;
        if let Some((base, ipa)) = self.memory {
            assert_eq!(base, at);
            return Some(ipa);
        }
        if !at.is_multiple_of(HOST_PAGE) || !mem.len.is_multiple_of(HOST_PAGE) {
            return None;
        }
        let mut space = self.machine.space.lock().unwrap();
        let ipa = match space.memories.get_mut(&at) {
            Some(m) => {
                m.2 += 1;
                m.0
            }
            None => {
                let ipa = space.map(mem.base, mem.len)?;
                space.memories.insert(at, (ipa, mem.len, 1));
                ipa
            }
        };
        self.memory = Some((at, ipa));
        Some(ipa)
    }

    /// Maps the page of va, and its neighbours the kernel has mapped, if it allows `need`.
    fn fill(&mut self, mem: &Mem, memory: u64, va: u64, need: u64) -> bool {
        const AROUND: u64 = 16;
        if mem.walk(va, need).is_none() {
            return false;
        }
        if self.used + 3 > TABLES {
            self.flush_all();
        }
        let mut t = 0;
        for level in (1..4).rev() {
            let e = unsafe { self.table(t).add(index(va, level)) };
            let d = unsafe { e.read() };
            t = if d == 0 {
                let new = self.used;
                self.used += 1;
                let at = self.ipa + HOST_PAGE as u64 + 4096 * new as u64;
                unsafe { e.write(at | 3) };
                new
            } else {
                self.table_at(d)
            };
        }
        let leaf = self.table(t);
        let first = va >> 12 & !(AROUND - 1);
        for vpn in first..first + AROUND {
            let Some((pte, page)) = mem.leaf(vpn << 12) else {
                continue;
            };
            let Some(d) = descriptor(pte, memory + page) else {
                continue;
            };
            let e = unsafe { leaf.add(index(vpn << 12, 0)) };
            let old = unsafe { e.read() };
            if old == d {
                if vpn == va >> 12 {
                    // The CPU is behind, not the table.
                    self.context().drop_page(va);
                }
                continue;
            }
            unsafe { e.write(d) };
            if old != 0 {
                // The CPU may still know what the page did not allow.
                self.context().drop_page(vpn << 12);
            }
            if pte & PTE_X == PTE_X {
                self.context().todo |= FLUSH_CODE;
            }
        }
        true
    }

    /// The last time the guest was told since `run` began, on the VM's clock, or 0.
    pub fn told(&mut self) -> u64 {
        self.context().told
    }

    /// Runs the context until the kernel or the emulator is needed. `left` counts nanoseconds.
    /// None: this thread has no virtual CPU, and nothing ran.
    pub fn run(
        &mut self,
        mem: &Mem,
        irq: *const u32,
        kick: &Kick,
        clock: Option<u64>,
        left: &mut u64,
    ) -> Option<Stopped> {
        let memory = self.memory(mem)?;
        let bases = clock_bases(mem);
        let c = self.context();
        c.clock = bases.map(|base| match (clock, base) {
            (Some(clock), Some(base)) => [clock.wrapping_sub(base), 1],
            _ => [0; 2],
        });
        c.told = 0;
        VCPU.with_borrow_mut(|vcpu| {
            if vcpu.is_none() {
                *vcpu = Vcpu::new(self.machine);
            }
            let vcpu = vcpu.as_mut()?;
            kick.irq.store(irq.cast_mut(), Ordering::SeqCst);
            kick.running.store(vcpu.id + 1, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            let stopped = self.run_on(vcpu, mem, memory, irq, kick, left);
            let c = self.context();
            if c.told != 0 {
                c.told = c.told.wrapping_add(clock.unwrap_or(0));
            }
            kick.running.store(0, Ordering::SeqCst);
            Some(stopped)
        })
    }

    fn run_on(
        &mut self,
        vcpu: &mut Vcpu,
        mem: &Mem,
        memory: u64,
        irq: *const u32,
        kick: &Kick,
        left: &mut u64,
    ) -> Stopped {
        let start = unsafe { mach_absolute_time() };
        let budget = *left;
        // The counter runs at 24 MHz.
        let end = start.saturating_add((budget.saturating_mul(3) / 125).max(1));
        unsafe { hv_vcpu_set_sys_reg(vcpu.id, CNTV_CVAL_EL0, end) };
        let stopped = loop {
            // SAFETY: the word is in the VM's memory.
            if kick.stop.swap(false, Ordering::SeqCst)
                || unsafe { irq.read_volatile() } != 0
                || unsafe { mach_absolute_time() } >= end
            {
                break Stopped::Rest;
            }
            self.exits += 1;
            if !self.enter(vcpu) {
                continue; // an interrupt: look again
            }
            let c = self.context();
            let class = c.esr >> 26 & 63;
            match class {
                0x15 => {
                    // SVC: the emulator takes it, from the instruction itself.
                    c.pc -= 4;
                    system_call(&c.x);
                    break Stopped::One;
                }
                0x20 | 0x24 => {
                    let write = class == 0x24 && c.esr >> 6 & 1 == 1;
                    let (va, pc) = (c.far << 8 >> 8, c.pc);
                    // Translation, access flag and permission faults only
                    let known = matches!(c.esr >> 2 & 15, 1..=3);
                    let need = match (class, write) {
                        (0x20, _) => PTE_X,
                        (_, true) => PTE_W,
                        _ => PTE_R,
                    };
                    self.faults += 1;
                    if known && self.fill(mem, memory, va, need) {
                        continue;
                    }
                    let insn = mem.walk(pc, PTE_X).map(|p| mem.r32(p + (pc & 0xffc)));
                    if write
                        && insn.is_some_and(|w| w & 0x3fc0_0000 == 0x0800_0000 && w >> 23 & 1 == 0)
                    {
                        break Stopped::Exclusive;
                    }
                    break Stopped::One;
                }
                _ => break Stopped::One,
            }
        };
        let ns = (unsafe { mach_absolute_time() } - start).saturating_mul(125) / 3;
        *left = budget.saturating_sub(ns.max(1));
        stopped
    }

    /// One stay in the guest. True: an exception; false: an interrupt.
    fn enter(&mut self, vcpu: &mut Vcpu) -> bool {
        const EL1: u64 = 0x3c5; // EL1h, all masked
        let (code, context) = (self.machine.enter, LINEAR + self.ipa);
        // SAFETY: calls on this thread's CPU; it can only reach what stage 2 maps.
        unsafe {
            if vcpu.timer_masked {
                hv_vcpu_set_vtimer_mask(vcpu.id, false);
                vcpu.timer_masked = false;
            }
            hv_vcpu_set_reg(vcpu.id, REG_PC, code);
            hv_vcpu_set_reg(vcpu.id, REG_CPSR, EL1);
            hv_vcpu_set_reg(vcpu.id, REG_X0, context);
            // The front of kw_regs has only the flags; EL0 runs with interrupts on.
            let c = self.context();
            c.spsr = c.spsr & 0xf000_0000 | 0x340;
            hv_vcpu_set_sys_reg(vcpu.id, 0xe208, context); // SP_EL1
            loop {
                let r = hv_vcpu_run(vcpu.id);
                assert_eq!(r, 0, "hv_vcpu_run");
                let exit = vcpu.exit.read_volatile();
                match exit.reason {
                    EXIT_EXCEPTION
                        if exit.syndrome >> 26 == 0x16 && exit.syndrome & 0xffff == 1 =>
                    {
                        return self.context().irq == 0;
                    }
                    EXIT_CANCELED => {}
                    EXIT_VTIMER => vcpu.timer_masked = true,
                    _ => panic!(
                        "hypervisor exit {} {:#x} at {:#x} {:#x}, pc {:#x}",
                        exit.reason,
                        exit.syndrome,
                        exit.va,
                        exit.pa,
                        self.context().pc
                    ),
                }
                // Let the EL1 code store the registers: an IRQ is taken as soon as EL0 runs.
                hv_vcpu_set_pending_interrupt(vcpu.id, 0, true);
            }
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let mut space = self.machine.space.lock().unwrap();
        if let Some((at, ipa)) = self.memory
            && let Some(m) = space.memories.get_mut(&at)
        {
            m.2 -= 1;
            if m.2 == 0 {
                let len = m.1;
                space.memories.remove(&at);
                space.unmap(ipa, len);
            }
        }
        space.unmap(self.ipa, self.region.len);
        space.asids.push(self.asid);
    }
}

fn index(va: u64, level: u32) -> usize {
    (va >> (12 + 9 * level)) as usize & 511
}

/// The CPU's form of a kernel PTE. None: EL0 may do nothing there yet.
fn descriptor(pte: u64, ipa: u64) -> Option<u64> {
    let can = |need: u64| pte & need == need;
    let (r, w, x) = (can(PTE_R), can(PTE_W), can(PTE_X));
    if !(r || w || x) {
        return None;
    }
    // AP[2:1]: EL0 read-write, read-only, or nothing beside running it
    let access = if w {
        1
    } else if r {
        3
    } else {
        2
    };
    let no_exec = if x { 0 } else { 1 << 54 };
    // PXN, nG, AF, inner shareable, page
    Some(ipa | 1 << 53 | no_exec | 1 << 11 | 1 << 10 | 3 << 8 | access << 6 | 3)
}

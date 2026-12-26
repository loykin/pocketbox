//! Experimental direct JIT: runs the guest's A64 user code as host code, with the kernel's own
//! emulator for whatever is not translated. `arm64` translates for macOS on Apple silicon, `x64`
//! for x86-64 hosts with AVX2, FMA and BMI2.
//!
//! Turned on by `POCKETBOX_JIT=1` or [`prefer`], where it is [`supported`]. `patch` makes the kernel call [`Direct::run`] before its
//! emulator and [`Direct::after`] behind it. The contract followed is that of `kw_run`: registers
//! are in `kw_regs` at every return, the budget is never exceeded, and the kernel flushes after it
//! takes a mapping away.

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hv;
pub mod patch;
#[cfg(target_arch = "aarch64")]
mod simd;
mod soft;
pub mod workers;

/// Without a hypervisor to use.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod hv {
    #[derive(Default)]
    pub struct Kick;
    impl Kick {
        pub fn check(&self) {}
        pub fn stop(&self) {}
    }
    pub struct Guest;
    impl Guest {
        pub fn new(_: &std::sync::Arc<Kick>) -> Option<Self> {
            None
        }
        pub fn flush_all(&mut self) {}
        pub fn flush_page(&mut self, _: u64) {}
    }
    pub fn stop_all() {}
    pub fn rest() {}
}
mod clock;
pub use clock::{clock_read, same_moment, ticks_ns, time_of_day_read};
pub use hv::{Kick, rest};
#[cfg(test)]
mod tests;
#[cfg(target_arch = "x86_64")]
mod x64;

#[cfg(target_arch = "aarch64")]
use arm64 as backend;
#[cfg(target_arch = "x86_64")]
use x64 as backend;
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod backend {
    pub const TAG_SHIFT: u32 = 0;
    pub fn translate(_: u64, _: Option<u64>, _: &[u32; 1024], _: usize) -> Option<super::Block> {
        None
    }
    pub fn flags_in(nzcv: u32) -> u64 {
        nzcv as u64
    }
    pub fn flags_out(flags: u64) -> u32 {
        flags as u32
    }
}

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// Whether this process uses the direct JIT.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let wanted = match std::env::var_os("POCKETBOX_JIT") {
            Some(v) => v == "1",
            None => PREFERRED.load(Ordering::Relaxed),
        };
        wanted && supported()
    })
}

static PREFERRED: AtomicBool = AtomicBool::new(false);

/// Makes it the default of this process, before the first VM.
pub fn prefer() {
    PREFERRED.store(true, Ordering::Relaxed);
}

/// Whether this host can run it.
pub fn supported() -> bool {
    arena::supported()
}

/// The names Cranelift has for what a kernel compiled for others may use of the processor: no more
/// than the JIT needs anyway, or on a Mac what the first one with Apple silicon had.
pub const KERNEL_FEATURES: &[&str] = if cfg!(target_arch = "x86_64") {
    &[
        "has_cmpxchg16b",
        "has_sse3",
        "has_ssse3",
        "has_sse41",
        "has_sse42",
        "has_popcnt",
        "has_avx",
        "has_avx2",
        "has_fma",
        "has_bmi1",
        "has_bmi2",
        "has_lzcnt",
    ]
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    &["has_lse", "has_fp16", "has_dotprod"]
} else {
    &[]
};

const TLB_BITS: u32 = 15;
const JUMP_BITS: u32 = 16;
const JUMP_MIX: u32 = 15;
const NONE: u64 = u64::MAX;

#[derive(Clone, Copy)]
#[repr(C)]
#[cfg_attr(target_arch = "aarch64", repr(align(16)))]
struct TlbEntry {
    read: u64,
    read_add: u64,
    write: u64,
    write_add: u64,
}

const EMPTY: TlbEntry = TlbEntry {
    read: NONE,
    read_add: 0,
    write: NONE,
    write_add: 0,
};

/// What translated code and the entry code reach through x25 (A64) or rbp (x86-64).
#[repr(C, align(16))]
struct State {
    x: [u64; 32], // x[31] is SP
    v: [[u64; 2]; 32],
    counter: i64,
    jumps: *const [u64; 2],
    irq: *const u32,
    exit: usize,
    pc: u64,
    /// The address of the page whose code runs. The code itself does not know it.
    page: u64,
    site: u64,
    ea: u64,
    nzcv: u64, // as the backend keeps it, see flags_in
    fpcr: u64,
    fpsr: u64,
    tpidr: u64,
    reserved: [u64; 2], // the address and value of the open load-exclusive
    host_sp: u64,
    host_fpcr: u64,
    mxcsr: [u32; 2], // the guest's and the host's
    tlb: [TlbEntry; 1 << TLB_BITS],
}

struct Offsets {
    exit: usize,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    fpsr: usize,
    irq: usize,
    jumps: usize,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    nzcv: usize,
    page: usize,
    pc: usize,
    reserved: usize,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    site: usize,
    tpidr: usize,
    tlb: usize,
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    v: usize,
}

const STATE: Offsets = Offsets {
    exit: offset_of!(State, exit),
    fpsr: offset_of!(State, fpsr),
    irq: offset_of!(State, irq),
    jumps: offset_of!(State, jumps),
    nzcv: offset_of!(State, nzcv),
    page: offset_of!(State, page),
    pc: offset_of!(State, pc),
    reserved: offset_of!(State, reserved),
    site: offset_of!(State, site),
    tpidr: offset_of!(State, tpidr),
    tlb: offset_of!(State, tlb),
    v: offset_of!(State, v),
};

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// The TLB lacks the page of `State::ea`.
    Miss { write: bool, size: u32 },
    /// A jump inside the page, to be patched.
    Link,
    /// The block needs more instructions than are left.
    Budget,
    /// The emulator has to run the instruction at pc.
    Fallback,
    /// Go on at `State::pc`.
    Lookup,
    /// `soft` runs this instruction, then the block goes on.
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    Helper(u32),
}

/// A place where translated code returns to Rust.
#[derive(Clone, Copy)]
struct Site {
    kind: Kind,
    /// Less `State::page`.
    pc: u64,
    /// Instructions charged but not run.
    refund: u32,
    /// Where to patch (Link) or resume (Miss, Helper): an offset into the block, then an address.
    at: usize,
}

struct Block {
    code: Vec<u8>,
    sites: Vec<Site>,
}

#[derive(Default, Clone, Copy)]
struct Stats {
    blocks: u64,
    native: u64,
    fallbacks: u64,
    helpers: u64,
    misses: u64,
    lookups: u64,
    links: u64,
    flushes: u64,
    resets: u64,
}

/// Host address of the block at each instruction of a page; 0: none, 1: the emulator's.
type Blocks = Box<[usize; 1024]>;

/// The code translated from one physical page. Programs and libraries mostly get other addresses
/// each time they are started, so there is code for any address, which has to look its own up.
/// Code for one address does not, and is a little faster.
struct CodePage {
    copy: Box<[u32; 1024]>,
    /// The address `own` is for: the first the page was seen at, then where it is much used.
    only: u64,
    own: Blocks,
    any: Option<Blocks>,
    /// Where else the page was running when time was up, and how often in a row.
    busy: (u64, u32),
}

/// How often that is until it gets code for that address: a short program does not get there.
const BUSY: u32 = 4;

impl CodePage {
    fn new(copy: Box<[u32; 1024]>, only: u64) -> Self {
        Self {
            copy,
            only,
            own: Box::new([0; 1024]),
            any: None,
            busy: (NONE, 0),
        }
    }

    /// The blocks to run at an address of the page.
    fn blocks(&mut self, here: u64) -> &mut [usize; 1024] {
        if here == self.only {
            &mut self.own
        } else {
            self.any.get_or_insert_with(|| Box::new([0; 1024]))
        }
    }

    /// Time was up while it ran at this address. Says whether that has other code from now on.
    fn time_up(&mut self, here: u64) -> bool {
        if here == self.only {
            return false;
        }
        if self.busy.0 != here {
            self.busy = (here, 0);
        }
        self.busy.1 += 1;
        if self.busy.1 < BUSY {
            return false;
        }
        // What is replaced stays in the arena, where jumps from its address may lead.
        *self = Self {
            any: self.any.take(),
            ..Self::new(self.copy.clone(), here)
        };
        true
    }
}

/// The guest's memory during one call.
#[derive(Clone, Copy)]
struct Mem {
    base: *mut u8,
    len: usize,
    phys_base: u64,
    pgd: u64,
}

impl Mem {
    fn at(&self, addr: u64, len: usize) -> *mut u8 {
        let ok = usize::try_from(addr)
            .ok()
            .and_then(|a| a.checked_add(len))
            .is_some_and(|end| end <= self.len);
        assert!(ok, "direct JIT: {addr:#x} is outside the VM's memory");
        // SAFETY: just checked to be inside the memory.
        unsafe { self.base.add(addr as usize) }
    }
    fn r64(&self, a: u64) -> u64 {
        unsafe { self.at(a, 8).cast::<u64>().read_volatile() }
    }
    fn w64(&self, a: u64, v: u64) {
        unsafe { self.at(a, 8).cast::<u64>().write_volatile(v) }
    }
    fn r32(&self, a: u64) -> u32 {
        unsafe { self.at(a, 4).cast::<u32>().read_volatile() }
    }
    fn w32(&self, a: u64, v: u32) {
        unsafe { self.at(a, 4).cast::<u32>().write_volatile(v) }
    }

    /// The linear address of the page va is mapped to with all of the PTE bits `need`.
    fn walk(&self, va: u64, need: u64) -> Option<u64> {
        let (pte, page) = self.leaf(va)?;
        (pte & need == need).then_some(page)
    }

    /// The PTE of va and the linear address of its page.
    fn leaf(&self, va: u64) -> Option<(u64, u64)> {
        const V: u64 = 1;
        const RWX: u64 = 0xe;
        if va >> 48 != 0 {
            return None;
        }
        let mut table = self.phys_base.wrapping_add(self.pgd);
        for level in (0..4).rev() {
            let a = table.checked_add(((va >> (12 + 9 * level)) & 511) * 8)?;
            if a.checked_add(8)? > self.len as u64 {
                return None;
            }
            let pte = self.r64(a);
            if pte & V == 0 {
                return None;
            }
            let page = self
                .phys_base
                .wrapping_add(((pte >> 10) & ((1 << 44) - 1)) << 12);
            if level > 0 {
                if pte & RWX != 0 {
                    return None;
                }
                table = page;
            } else if page & 0xfff == 0 && page.checked_add(4096)? <= self.len as u64 {
                return Some((pte, page));
            }
        }
        None
    }
}

const PTE_R: u64 = 1 << 1 | 1 << 4 | 1 << 6; // R, U, A
const PTE_W: u64 = 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7; // W, U, A, D
const PTE_X: u64 = 1 << 3 | 1 << 4 | 1 << 6; // X, U, A

// struct kw_cpu and struct kw_regs
const CPU_PHYS_BASE: u64 = 0;
const CPU_PGD: u64 = 8;
const CPU_IRQ: u64 = 16;
const CPU_BUDGET: u64 = 24;
const CPU_ICOUNT: u64 = 32;
const REGS_PC: u64 = 256;
const REGS_NZCV: u64 = 264;
const REGS_FPCR: u64 = 268;
const REGS_FPSR: u64 = 272;
const REGS_TPIDR: u64 = 280;
const REGS_V: u64 = 288;
const EV_BUDGET: i32 = 0;
const EV_SYSCALL: i32 = 1;
/// The system call instruction, `SVC #0`.
const SVC: u32 = 0xd400_0001;

enum Stop {
    /// The emulator runs one instruction, then translated code goes on.
    One,
    /// The emulator runs what is left, or sees the interrupt.
    Rest,
}

impl State {
    fn new(jumps: *const [u64; 2]) -> Box<Self> {
        // SAFETY: zero is a value of every field. It is too large to be made on the stack.
        let mut st = unsafe { Box::<Self>::new_zeroed().assume_init() };
        st.jumps = jumps;
        st.exit = arena::exit_address();
        st.reserved = [NONE, 0];
        st.mxcsr = [MXCSR, 0];
        st.tlb.fill(EMPTY);
        st
    }
}

/// All exceptions masked, none seen.
const MXCSR: u32 = 0x1f80;

/// The FPSR bits for the exceptions MXCSR has seen.
fn fpsr_of(mxcsr: u32) -> u64 {
    // IE, ZE, OE, UE, PE to IOC, DZC, OFC, UFC, IXC
    (mxcsr & 1 | mxcsr >> 1 & 0x1e) as u64
}

/// Where the jump cache keeps pc. The higher bits are mixed in, or programs and libraries whose
/// addresses differ by a multiple of its size would push each other out at every call.
fn jump_slot(pc: u64) -> usize {
    ((pc ^ pc >> JUMP_MIX) as usize >> 2) & ((1 << JUMP_BITS) - 1)
}

/// An empty jump cache. The last slot has a second place too.
fn no_jumps() -> Box<[[u64; 2]]> {
    vec![[NONE, 0]; (1 << JUMP_BITS) + 1].into_boxed_slice()
}

/// How a TLB entry names a virtual page.
fn tag(vpn: u64) -> u64 {
    vpn << backend::TAG_SHIFT
}

/// Code pages kept, each of which takes 12 or 20 KiB: enough for 32 MiB of code in use.
const MAX_PAGES: usize = 8192;

/// The direct JIT of one vCPU.
pub struct Direct {
    st: Box<State>,
    jumps: Box<[[u64; 2]]>,
    arena: Arena,
    sites: Vec<Site>,
    pages: HashMap<u64, CodePage>,
    /// Virtual pages whose code was compared with memory since the last flush.
    checked: HashMap<u64, u64>,
    /// Budget held back while the emulator runs one instruction.
    rest: u64,
    /// Instructions the emulator still runs one by one, see `run`.
    steps: u32,
    /// The kernel's registers of the task if the emulator may meet a system call by itself, or 0.
    unseen: u64,
    pgd: u64,
    epoch: u64,
    zero: Box<u32>,
    /// Entries of the TLB and the jump cache written since they were last emptied: a guest
    /// flushes at every switch of address space, mostly after using few of them.
    tlb_used: Vec<u16>,
    jumps_used: Vec<u32>,
    stats: Stats,
    /// With POCKETBOX_STATS: how often the emulator ran each kind of instruction.
    left: Option<HashMap<u32, u64>>,
    hv: Option<hv::Guest>,
    kick: Arc<Kick>,
}

// SAFETY: the raw pointers in State point into boxes Direct owns, or into the VM's memory and
// are set anew at each run.
unsafe impl Send for Direct {}

impl Direct {
    pub fn new() -> Option<Self> {
        let arena = Arena::new()?;
        let jumps = no_jumps();
        let st = State::new(jumps.as_ptr());
        let kick = Arc::default();
        Some(Self {
            st,
            jumps,
            arena,
            sites: Vec::new(),
            pages: HashMap::new(),
            checked: HashMap::new(),
            rest: 0,
            steps: 0,
            unseen: 0,
            pgd: NONE,
            epoch: 0,
            zero: Box::new(0),
            tlb_used: Vec::new(),
            jumps_used: Vec::new(),
            stats: Stats::default(),
            left: std::env::var_os("POCKETBOX_STATS").map(|_| HashMap::new()),
            hv: hv::Guest::new(&kick),
            kick,
        })
    }

    /// To be used from other threads, without waiting for this CPU.
    pub fn kick(&self) -> Arc<Kick> {
        Arc::clone(&self.kick)
    }

    fn forget_jumps(&mut self) {
        for i in self.jumps_used.drain(..) {
            self.jumps[i as usize] = [NONE, 0];
        }
    }

    /// Follows kw_flush_tlb_range(start, end); an empty range is everything.
    pub fn flush(&mut self, start: u64, end: u64) {
        self.stats.flushes += 1;
        let (first, last) = (start >> 12, end.wrapping_sub(1) >> 12);
        if end == NONE || last.wrapping_sub(first) >= 256 {
            for i in self.tlb_used.drain(..) {
                self.st.tlb[i as usize] = EMPTY;
            }
            self.checked.clear();
            self.forget_jumps();
            if let Some(hv) = &mut self.hv {
                hv.flush_all();
            }
            return;
        }
        if end <= start {
            return;
        }
        let mut code = false;
        for vpn in first..=last {
            let e = &mut self.st.tlb[vpn as usize & ((1 << TLB_BITS) - 1)];
            if e.read == tag(vpn) {
                e.read = NONE;
            }
            if e.write == tag(vpn) {
                e.write = NONE;
            }
            code |= self.checked.remove(&vpn).is_some();
            if let Some(hv) = &mut self.hv {
                hv.flush_page(vpn << 12);
            }
        }
        if code {
            self.forget_jumps();
        }
    }

    /// Runs guest code from regs as far as translated code goes.
    ///
    /// # Safety
    /// `clock` is what to add to `ticks_ns` for the VM's clock, if the guest may read that without
    /// asking the kernel. Returns the last time it read, or 0.
    ///
    /// `base` must point to `len` bytes of guest memory that stays mapped during the call, and no
    /// other task may run on this vCPU meanwhile.
    pub unsafe fn run(
        &mut self,
        base: *mut u8,
        len: usize,
        cpu: u64,
        regs: u64,
        clock: Option<u64>,
    ) -> u64 {
        let mut mem = Mem {
            base,
            len,
            phys_base: 0,
            pgd: 0,
        };
        mem.phys_base = mem.r64(cpu + CPU_PHYS_BASE);
        mem.pgd = mem.r64(cpu + CPU_PGD);
        let epoch = mem.r64(patch::CODE_EPOCH as u64);
        if mem.pgd != self.pgd || epoch != self.epoch {
            self.pgd = mem.pgd;
            self.epoch = epoch;
            self.flush(0, NONE);
        }
        self.unseen = regs;
        let start = mem.r64(cpu + CPU_BUDGET);
        if self.rest == 0 {
            // Entering user mode closes the exclusive monitor.
            self.st.reserved = [NONE, 0];
            self.steps = 0;
        }
        self.rest = 0;
        let irq = mem.r64(cpu + CPU_IRQ);
        self.st.irq = if irq == 0 {
            &*self.zero
        } else {
            mem.at(irq, 4).cast()
        };
        let pending = |st: &State| unsafe { st.irq.read_volatile() != 0 };
        if start == 0 || pending(&self.st) {
            return 0;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(told) = self.run_hv(&mem, cpu, regs, start, clock) {
            return told;
        }
        // AHP, DN, FZ, RMode and FZ16: never the trap enables.
        self.st.fpcr = mem.r32(regs + REGS_FPCR) as u64 & 0x07c8_0000;
        if cfg!(target_arch = "x86_64") && self.st.fpcr != 0 {
            // x64 only translates for the default rounding and NaN handling.
            return 0;
        }
        self.st.mxcsr[0] = MXCSR;

        // SAFETY: both ranges are checked by `at`; the guest's registers are plain data.
        unsafe {
            let x = mem.at(regs, 800);
            std::ptr::copy_nonoverlapping(x.cast(), self.st.x.as_mut_ptr(), 32);
            std::ptr::copy_nonoverlapping(
                x.add(REGS_V as usize).cast(),
                self.st.v.as_mut_ptr(),
                32,
            );
        }
        self.st.nzcv = backend::flags_in(mem.r32(regs + REGS_NZCV));
        self.st.fpsr = mem.r32(regs + REGS_FPSR) as u64;
        self.st.tpidr = mem.r64(regs + REGS_TPIDR);
        let mut pc = untag(mem.r64(regs + REGS_PC));
        let bases = clock::bases(&mem);
        let mut told = 0;

        arena::writable(false);
        let mut left = start;
        let mut resume = None;
        arena::fpsr_in(&self.st);
        let stop = loop {
            if pending(&self.st) && resume.is_none() {
                break Stop::Rest;
            }
            let code = match resume.take() {
                Some(at) => at,
                None if self.steps > 0 => {
                    self.steps -= 1;
                    break Stop::One;
                }
                None => match self.lookup(&mem, pc) {
                    Some(at) => {
                        self.st.page = pc & !0xfff;
                        at
                    }
                    None => break Stop::One,
                },
            };
            self.st.counter = left as i64;
            // SAFETY: code is an address in the arena that translate made for this state.
            unsafe { arena::enter(&mut *self.st, code) };
            let site = self.sites[self.st.site as usize];
            let site_pc = self.st.page.wrapping_add(site.pc);
            left = self.st.counter as u64;
            match site.kind {
                Kind::Miss { write, size } => {
                    self.stats.misses += 1;
                    if self.fill(&mem, write, size) {
                        resume = Some(site.at);
                    } else {
                        if write && self.st.reserved[0] == self.st.ea {
                            // A store-exclusive to a page not writable yet. The emulator did not
                            // see the load-exclusive, so there the store fails without a fault,
                            // and the guest would retry forever. Let it run the next round of the
                            // retry loop, and so raise the fault.
                            self.steps = 32;
                        }
                        left = left.wrapping_add(site.refund as u64);
                        pc = site_pc;
                        break Stop::One;
                    }
                }
                Kind::Link => {
                    self.stats.links += 1;
                    pc = site_pc;
                    let resets = self.stats.resets;
                    if let Some(target) = self.lookup(&mem, pc)
                        && resets == self.stats.resets
                    {
                        self.arena.patch_branch(site.at, target);
                    }
                }
                Kind::Budget => {
                    left = left.wrapping_add(site.refund as u64);
                    pc = site_pc;
                    break Stop::Rest;
                }
                Kind::Fallback => {
                    left = left.wrapping_add(site.refund as u64);
                    pc = site_pc;
                    if self.word(&mem, pc) == Some(SVC) {
                        let x = &mut self.st.x;
                        if x[8] == clock::CLOCK_GETTIME
                            && left > 0
                            && let Some(ahead) = clock
                            && let Some(now) = clock::gettime(&mem, x, ahead, &bases)
                        {
                            x[0] = 0;
                            told = now;
                            left -= 1;
                            pc += 4;
                            continue;
                        }
                        clock::system_call(x);
                    }
                    self.unseen = 0;
                    break Stop::One;
                }
                Kind::Lookup => {
                    self.stats.lookups += 1;
                    pc = untag(self.st.pc);
                }
                Kind::Helper(w) => {
                    self.stats.helpers += 1;
                    soft::run(&mut self.st, w);
                    resume = Some(site.at);
                }
            }
        };

        arena::fpsr_out(&mut self.st);
        if matches!(stop, Stop::Rest) {
            self.time_up(pc);
        }

        // SAFETY: as above.
        unsafe {
            let x = mem.at(regs, 800);
            std::ptr::copy_nonoverlapping(self.st.x.as_ptr(), x.cast(), 32);
            std::ptr::copy_nonoverlapping(self.st.v.as_ptr(), x.add(REGS_V as usize).cast(), 32);
        }
        mem.w64(regs + REGS_PC, pc);
        mem.w32(regs + REGS_NZCV, backend::flags_out(self.st.nzcv));
        let fpsr = self.st.fpsr | fpsr_of(self.st.mxcsr[0]);
        mem.w32(regs + REGS_FPSR, fpsr as u32);
        mem.w64(regs + REGS_TPIDR, self.st.tpidr);
        let ran = start - left;
        self.stats.native += ran;
        mem.w64(
            cpu + CPU_ICOUNT,
            mem.r64(cpu + CPU_ICOUNT).wrapping_add(ran),
        );
        if matches!(stop, Stop::One) && left > 0 {
            self.stats.fallbacks += 1;
            if self.left.is_some()
                && let Some(w) = self.word(&mem, pc)
                && let Some(count) = &mut self.left
            {
                let w = match w {
                    // By system call
                    SVC => 0xffff_0000 | self.st.x[8] as u32,
                    // Without the register numbers
                    w => w & 0xffe0_fc00,
                };
                *count.entry(w).or_default() += 1;
            }
            self.rest = left - 1;
            left = 1;
        }
        mem.w64(cpu + CPU_BUDGET, left);
        told
    }

    /// The task goes back to the kernel at pc for no reason of its own.
    fn time_up(&mut self, pc: u64) {
        if let Some(page) = self.checked.get(&(pc >> 12))
            && let Some(code) = self.pages.get_mut(page)
            && code.time_up(pc & !0xfff)
        {
            self.forget_jumps();
        }
    }

    /// The instruction at pc as it was translated.
    fn word(&self, mem: &Mem, pc: u64) -> Option<u32> {
        let vpn = pc >> 12;
        let index = (pc as usize >> 2) & 1023;
        match self.checked.get(&vpn) {
            Some(&page) => Some(self.pages.get(&page)?.copy[index]),
            None => Some(mem.r32(mem.walk(pc, PTE_X)? + (pc & 0xffc))),
        }
    }

    /// Runs on the hypervisor. None: it cannot be had, and nothing ran. Instructions are not
    /// counted there, so a nanosecond stands for one.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn run_hv(
        &mut self,
        mem: &Mem,
        cpu: u64,
        regs: u64,
        start: u64,
        clock: Option<u64>,
    ) -> Option<u64> {
        const FRONT: usize = 800;
        let hv = self.hv.as_mut()?;
        let mut told = 0;
        let mut left = start;
        let stop = if self.steps > 0 {
            self.steps -= 1;
            hv::Stopped::One
        } else {
            // SAFETY: `at` checks the range, and the context starts as kw_regs does.
            let kernel = mem.at(regs, FRONT);
            unsafe {
                std::ptr::copy_nonoverlapping(kernel, (&raw mut *hv.context()).cast(), FRONT);
            }
            hv.context().fpcr &= 0x07c8_0000;
            let stop = hv.run(mem, self.st.irq, &self.kick, clock, &mut left)?;
            told = hv.told();
            if !matches!(stop, hv::Stopped::Rest) {
                self.unseen = 0;
            }
            let c = hv.context();
            c.spsr &= 0xf000_0000;
            c.pc = untag(c.pc);
            unsafe { std::ptr::copy_nonoverlapping((&raw const *c).cast(), kernel, FRONT) };
            stop
        };
        let ran = start - left;
        self.stats.native += ran;
        mem.w64(
            cpu + CPU_ICOUNT,
            mem.r64(cpu + CPU_ICOUNT).wrapping_add(ran),
        );
        if matches!(stop, hv::Stopped::Exclusive) {
            // As for the JIT, see `run`.
            self.steps = 32;
        }
        if !matches!(stop, hv::Stopped::Rest) {
            self.stats.fallbacks += 1;
            if let Some(left) = &mut self.left {
                let pc = mem.r64(regs + REGS_PC);
                let word = mem.walk(pc, PTE_X).map(|p| mem.r32(p + (pc & 0xffc)));
                let word = match word.unwrap_or(0) {
                    // By system call
                    0xd400_0001 => 0xffff_0000 | mem.r64(regs + 64) as u32,
                    w => w,
                };
                *left.entry(word).or_default() += 1;
            }
            // Something has to be left for the emulator's instruction.
            left = left.max(1);
            self.rest = left - 1;
            left = 1;
        }
        mem.w64(cpu + CPU_BUDGET, left);
        Some(told)
    }

    /// After the emulator returned `event`: whether user code goes on without the kernel.
    ///
    /// # Safety
    /// As for [`Direct::run`].
    pub unsafe fn after(&mut self, base: *mut u8, len: usize, cpu: u64, event: i32) -> bool {
        let mem = Mem {
            base,
            len,
            phys_base: 0,
            pgd: 0,
        };
        if event == EV_SYSCALL && self.unseen != 0 {
            clock::system_call_passed(mem.r64(self.unseen + 64));
        }
        if self.rest == 0 {
            return false;
        }
        let budget = mem.r64(cpu + CPU_BUDGET) + self.rest;
        mem.w64(cpu + CPU_BUDGET, budget);
        let go_on = event == EV_BUDGET;
        if !go_on {
            self.rest = 0;
        }
        go_on
    }

    fn fill(&mut self, mem: &Mem, write: bool, size: u32) -> bool {
        let ea = self.st.ea;
        if (ea & 0xfff) + size as u64 > 4096 {
            return false;
        }
        let Some(page) = mem.walk(ea, if write { PTE_W } else { PTE_R }) else {
            return false;
        };
        let vpn = ea >> 12;
        let add = (mem.base as u64).wrapping_add(page).wrapping_sub(vpn << 12);
        let e = &mut self.st.tlb[vpn as usize & ((1 << TLB_BITS) - 1)];
        if e.read == NONE && e.write == NONE {
            // Flushing single pages leaves an entry here each time.
            if self.tlb_used.len() >= 4 << TLB_BITS {
                self.tlb_used.sort_unstable();
                self.tlb_used.dedup();
            }
            self.tlb_used
                .push((vpn as usize & ((1 << TLB_BITS) - 1)) as u16);
        }
        if write {
            (e.write, e.write_add) = (tag(vpn), add);
        } else {
            (e.read, e.read_add) = (tag(vpn), add);
        }
        true
    }

    /// The host code of the block at pc. None: the emulator runs the instruction there.
    fn lookup(&mut self, mem: &Mem, pc: u64) -> Option<usize> {
        if pc & 3 != 0 {
            return None;
        }
        let slot = jump_slot(pc);
        if self.jumps[slot][0] == pc {
            return Some(self.jumps[slot][1] as usize);
        }
        let (vpn, here) = (pc >> 12, pc & !0xfff);
        let page = match self.checked.get(&vpn) {
            Some(&page) => page,
            None => {
                let page = mem.walk(pc, PTE_X)?;
                let now = mem.at(page, 4096).cast::<[u32; 1024]>();
                // Another vCPU may write here; what counts is the copy, taken once.
                let now = Box::new(unsafe { now.read_volatile() });
                if self.pages.len() >= MAX_PAGES && !self.pages.contains_key(&page) {
                    self.reset();
                }
                if self.pages.get(&page).is_none_or(|p| p.copy != now) {
                    self.pages.insert(page, CodePage::new(now, here));
                }
                self.checked.insert(vpn, page);
                page
            }
        };
        let index = (pc as usize >> 2) & 1023;
        let code = self.pages.get_mut(&page).unwrap();
        let mut at = code.blocks(here)[index];
        if at == 0 {
            let only = (code.only == here).then_some(here);
            at = match backend::translate(pc & 0xfff, only, &code.copy, self.sites.len()) {
                None => 1,
                Some(block) => {
                    if !self.arena.fits(block.code.len()) {
                        self.reset();
                        // The page is gone with the rest: start over.
                        return self.lookup(mem, pc);
                    }
                    self.stats.blocks += 1;
                    let at = self.arena.place(&block.code);
                    self.sites.extend(block.sites.iter().map(|s| Site {
                        at: at + s.at,
                        ..*s
                    }));
                    at
                }
            };
            self.pages.get_mut(&page).unwrap().blocks(here)[index] = at;
        }
        if at == 1 {
            return None;
        }
        // What was here moves to the second place, where `dispatch` looks next.
        let old = std::mem::replace(&mut self.jumps[slot], [pc, at as u64]);
        if old[0] == NONE {
            self.jumps_used.push(slot as u32);
        } else if old[0] != pc {
            if self.jumps[slot + 1][0] == NONE {
                self.jumps_used.push(slot as u32 + 1);
            }
            self.jumps[slot + 1] = old;
        }
        Some(at)
    }

    fn reset(&mut self) {
        self.stats.resets += 1;
        self.arena.used = 0;
        self.sites.clear();
        self.pages.clear();
        self.checked.clear();
        self.forget_jumps();
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let (Some(_), Some(hv)) = (&self.left, &self.hv) {
            eprintln!("hypervisor: {} stays, {} faults", hv.exits, hv.faults);
        }
        if let Some(left) = &self.left {
            let s = self.stats;
            eprintln!(
                "direct JIT: {} blocks, {} KiB, {} M instructions, {} fallbacks, {} helpers, {} TLB misses, {} lookups, {} links, {} flushes, {} resets",
                s.blocks,
                self.arena.used / 1024,
                s.native / 1_000_000,
                s.fallbacks,
                s.helpers,
                s.misses,
                s.lookups,
                s.links,
                s.flushes,
                s.resets
            );
            let mut left: Vec<_> = left.iter().map(|(w, n)| (n, w)).collect();
            left.sort_unstable_by(|a, b| b.cmp(a));
            left.truncate(24);
            eprintln!("left to the emulator: {left:08x?}");
        }
    }
}

/// A branch reads the top byte of its target as zero.
fn untag(pc: u64) -> u64 {
    if pc >> 55 & 1 == 0 {
        pc & ((1 << 56) - 1)
    } else {
        pc
    }
}

use arena::Arena;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod arena {
    use super::{State, offset_of};

    const SIZE: usize = 120 << 20; // B reaches 128 MiB

    unsafe extern "C" {
        fn pocketbox_direct_enter(st: *mut State, code: usize);
        fn pocketbox_direct_exit();
        fn pthread_jit_write_protect_np(on: i32);
        fn sys_icache_invalidate(start: *const u8, len: usize);
    }

    // The entry saves what the ABI says a callee must keep, loads the guest's registers and jumps;
    // translated code comes back through the exit, which does the reverse. x16 carries the
    // address of a load or store both ways, x17 the code to enter or the site left from.
    std::arch::global_asm!(
        ".p2align 4",
        ".globl _pocketbox_direct_enter",
        "_pocketbox_direct_enter:",
        "stp x29, x30, [sp, #-160]!",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",
        "mov x25, x0",
        "mov x17, x1",
        "mov x9, sp",
        "mrs x10, fpcr",
        "str x9, [x25, #{host_sp}]",
        "str x10, [x25, #{host_fpcr}]",
        "ldr x9, [x25, #{fpcr}]",
        "ldr x11, [x25, #{nzcv}]",
        // Writing it is slow, and mostly both are the default.
        "cmp x9, x10",
        "b.eq 1f",
        "msr fpcr, x9",
        "1:",
        "msr nzcv, x11",
        "add x9, x25, #{v}",
        "ld1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [x9], #64",
        "ld1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [x9], #64",
        "ld1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [x9], #64",
        "ld1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [x9], #64",
        "ld1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [x9], #64",
        "ld1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [x9], #64",
        "ld1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [x9], #64",
        "ld1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [x9]",
        "ldr x26, [x25, #{counter}]",
        "ldr x16, [x25, #{ea}]",
        "ldr x27, [x25, #248]",
        "ldp x0, x1, [x25]",
        "ldp x2, x3, [x25, #16]",
        "ldp x4, x5, [x25, #32]",
        "ldp x6, x7, [x25, #48]",
        "ldp x8, x9, [x25, #64]",
        "ldp x10, x11, [x25, #80]",
        "ldp x12, x13, [x25, #96]",
        "ldp x14, x15, [x25, #112]",
        "ldp x19, x20, [x25, #152]",
        "ldp x21, x22, [x25, #168]",
        "add x28, x25, #{tlb}",
        "ldr x29, [x25, #232]",
        "ldr x30, [x25, #240]",
        "br x17",
        ".p2align 4",
        ".globl _pocketbox_direct_exit",
        "_pocketbox_direct_exit:",
        "str x17, [x25, #{site}]",
        "str x16, [x25, #{ea}]",
        "stp x0, x1, [x25]",
        "stp x2, x3, [x25, #16]",
        "stp x4, x5, [x25, #32]",
        "stp x6, x7, [x25, #48]",
        "stp x8, x9, [x25, #64]",
        "stp x10, x11, [x25, #80]",
        "stp x12, x13, [x25, #96]",
        "stp x14, x15, [x25, #112]",
        "stp x19, x20, [x25, #152]",
        "stp x21, x22, [x25, #168]",
        "str x29, [x25, #232]",
        "str x30, [x25, #240]",
        "str x27, [x25, #248]",
        "str x26, [x25, #{counter}]",
        "mrs x10, nzcv",
        "str x10, [x25, #{nzcv}]",
        "add x9, x25, #{v}",
        "st1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [x9], #64",
        "st1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [x9], #64",
        "st1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [x9], #64",
        "st1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [x9], #64",
        "st1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [x9], #64",
        "st1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [x9], #64",
        "st1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [x9], #64",
        "st1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [x9]",
        "ldr x10, [x25, #{host_fpcr}]",
        "ldr x11, [x25, #{fpcr}]",
        "ldr x9, [x25, #{host_sp}]",
        "cmp x11, x10",
        "b.eq 1f",
        "msr fpcr, x10",
        "1:",
        "mov sp, x9",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp d8, d9, [sp, #96]",
        "ldp d10, d11, [sp, #112]",
        "ldp d12, d13, [sp, #128]",
        "ldp d14, d15, [sp, #144]",
        "ldp x29, x30, [sp], #160",
        "ret",
        tlb = const super::STATE.tlb,
        host_sp = const offset_of!(State, host_sp),
        host_fpcr = const offset_of!(State, host_fpcr),
        fpcr = const offset_of!(State, fpcr),
        nzcv = const offset_of!(State, nzcv),
        v = const offset_of!(State, v),
        counter = const offset_of!(State, counter),
        ea = const offset_of!(State, ea),
        site = const offset_of!(State, site),
    );

    /// FPSR must hold the guest's, see `fpsr_in`.
    pub unsafe fn enter(st: *mut State, code: usize) {
        unsafe { pocketbox_direct_enter(st, code) }
    }

    /// Moving FPSR is slow, so it stays in the processor from the first `enter` of a run to the
    /// last: what runs between them computes nothing in floating point.
    pub fn fpsr_in(st: &State) {
        unsafe { std::arch::asm!("msr fpsr, {}", in(reg) st.fpsr, options(nomem, nostack)) }
    }
    pub fn fpsr_out(st: &mut State) {
        unsafe { std::arch::asm!("mrs {}, fpsr", out(reg) st.fpsr, options(nomem, nostack)) }
    }

    pub fn exit_address() -> usize {
        pocketbox_direct_exit as *const () as usize
    }

    pub fn supported() -> bool {
        true
    }

    /// Lets this thread write the arena, or run it.
    pub fn writable(on: bool) {
        unsafe { pthread_jit_write_protect_np(!on as i32) }
    }

    pub struct Arena {
        base: *mut u8,
        pub used: usize,
    }

    impl Arena {
        pub fn new() -> Option<Self> {
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    SIZE,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                    -1,
                    0,
                )
            };
            (base != libc::MAP_FAILED).then(|| Self {
                base: base.cast(),
                used: 0,
            })
        }

        pub fn fits(&self, len: usize) -> bool {
            self.used + len <= SIZE
        }

        fn write(&self, at: *mut u8, code: &[u8]) {
            writable(true);
            unsafe {
                std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len());
            }
            writable(false);
            unsafe { sys_icache_invalidate(at, code.len()) }
        }

        pub fn place(&mut self, code: &[u8]) -> usize {
            assert!(self.fits(code.len()));
            let at = unsafe { self.base.add(self.used) };
            self.write(at, code);
            self.used += code.len();
            at as usize
        }

        pub fn patch_branch(&mut self, at: usize, target: usize) {
            let inside =
                |a: usize| (self.base as usize..self.base as usize + self.used).contains(&a);
            assert!(inside(at) && inside(target));
            let d = (target as i64 - at as i64) >> 2;
            let b = 0x1400_0000 | (d as u32 & 0x03ff_ffff);
            self.write(at as *mut u8, &b.to_le_bytes());
        }
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.base.cast(), SIZE);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
use x64::arena;

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    target_arch = "x86_64"
)))]
mod arena {
    use super::State;
    pub struct Arena {
        pub used: usize,
    }
    pub fn supported() -> bool {
        false
    }
    impl Arena {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn fits(&self, _: usize) -> bool {
            unreachable!()
        }
        pub fn place(&mut self, _: &[u8]) -> usize {
            unreachable!()
        }
        pub fn patch_branch(&mut self, _: usize, _: usize) {
            unreachable!()
        }
    }
    pub fn fpsr_in(_: &State) {}
    pub fn fpsr_out(_: &mut State) {}
    pub unsafe fn enter(_: *mut State, _: usize) {
        unreachable!()
    }
    pub fn exit_address() -> usize {
        0
    }
    pub fn writable(_: bool) {}
}

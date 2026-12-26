//! Experiment: runs the x86-64 user code of the guest on an x86-64 processor without a
//! hypervisor. Instructions stay as they are but for their memory operands, which go through a
//! TLB, and for what changes the instruction pointer.
//!
//! A guest register is in the host register of the same name, but rsp in r15, and r10, r11 and r15
//! in the state, which the host's rsp points to. r10 and r11 are for the translator. The flags are
//! the processor's; they are saved around the TLB check where they are still needed. As compilers
//! and the ABI have it, they are taken to be of no use across calls and returns.

use super::x86dec::{ALL, Access, Insn, Kind, What, condition, decode, what};
use super::{Mem, PTE_R, PTE_W, PTE_X};
use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub const NONE: i32 = 0x100;
pub const ONE: i32 = 0x101;
const BUDGET: i32 = 0;
const SYSCALL: i32 = 1;
const FAULT: i32 = 2;
const INTERRUPT: i32 = 6;

const CPUS: usize = 64;
const TLB: usize = 8192;
const TLB_MASK: i32 = (TLB as i32 - 1) << 5;
const JUMPS: usize = 65536;
const ARENA: usize = 256 << 20;
/// Of the arena; the rest is for code seldom run.
const HOT: usize = 128 << 20;
const GUARD: usize = 256 << 10;

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    read: u64,
    write: u64,
    add: u64,
    pad: u64,
}

#[repr(C, align(64))]
struct State {
    r10: u64,
    r11: u64,
    r15: u64,
    fs: u64,
    gs: u64,
    stop: u32,
    site: u32,
    tmp: u64,
    rax: u64,
    flags: u64,
    /// Where a jump wants to go
    target: u64,
    other: u64,
    stack: Entry,
    host_rsp: u64,
    resume: u64,
    mxcsr: u32,
    host_mxcsr: u32,
    upper: u64,
    cpu: u64,
    /// By guest number, for the way in and out: [10], [11] and [15] are above.
    gpr: [u64; 16],
    ymm: [[u64; 4]; 16],
    tlb: [Entry; TLB],
    /// The same by another hash, asked when two pages want one place above
    tlb2: [Entry; TLB],
    jumps: [u64; JUMPS],
    /// By another hash, for when two blocks want one place above: (pc, body)
    jumps2: [[u64; 2]; JUMPS],
}

macro_rules! st {
    ($f:ident) => {
        offset_of!(State, $f) as i32
    };
}

#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    r"
    .p2align 4
    .globl pocketbox_x86_enter
pocketbox_x86_enter:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rdi + {host_rsp}], rsp
    stmxcsr [rdi + {host_mxcsr}]
    mov rsp, rdi
    ldmxcsr [rsp + {mxcsr}]
    cmp qword ptr [rsp + {upper}], 0
    je 2f
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    vmovdqu ymm\n, [rsp + {ymm} + 32 * \n]
    .endr
    jmp 3f
2:
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    vmovdqu xmm\n, [rsp + {ymm} + 32 * \n]
    .endr
3:
    push qword ptr [rsp + {flags}]
    popfq
    mov rax, [rsp + {gpr}]
    mov rcx, [rsp + {gpr} + 8]
    mov rdx, [rsp + {gpr} + 16]
    mov rbx, [rsp + {gpr} + 24]
    mov r15, [rsp + {gpr} + 32]
    mov rbp, [rsp + {gpr} + 40]
    mov rsi, [rsp + {gpr} + 48]
    mov rdi, [rsp + {gpr} + 56]
    mov r8, [rsp + {gpr} + 64]
    mov r9, [rsp + {gpr} + 72]
    mov r12, [rsp + {gpr} + 96]
    mov r13, [rsp + {gpr} + 104]
    mov r14, [rsp + {gpr} + 112]
    jmp qword ptr [rsp + {resume}]

    .p2align 4
    .globl pocketbox_x86_exit
pocketbox_x86_exit:
    mov [rsp + {gpr}], rax
    mov [rsp + {gpr} + 8], rcx
    mov [rsp + {gpr} + 16], rdx
    mov [rsp + {gpr} + 24], rbx
    mov [rsp + {gpr} + 32], r15
    mov [rsp + {gpr} + 40], rbp
    mov [rsp + {gpr} + 48], rsi
    mov [rsp + {gpr} + 56], rdi
    mov [rsp + {gpr} + 64], r8
    mov [rsp + {gpr} + 72], r9
    mov [rsp + {gpr} + 96], r12
    mov [rsp + {gpr} + 104], r13
    mov [rsp + {gpr} + 112], r14
    pushfq
    pop qword ptr [rsp + {flags}]
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    vmovdqu [rsp + {ymm} + 32 * \n], ymm\n
    .endr
    vzeroupper
    stmxcsr [rsp + {mxcsr}]
    ldmxcsr [rsp + {host_mxcsr}]
    mov rsp, [rsp + {host_rsp}]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret
",
    host_rsp = const offset_of!(State, host_rsp),
    host_mxcsr = const offset_of!(State, host_mxcsr),
    mxcsr = const offset_of!(State, mxcsr),
    upper = const offset_of!(State, upper),
    ymm = const offset_of!(State, ymm),
    flags = const offset_of!(State, flags),
    gpr = const offset_of!(State, gpr),
    resume = const offset_of!(State, resume),
);
unsafe extern "sysv64" {
    fn pocketbox_x86_enter(st: *mut State);
    fn pocketbox_x86_exit();
}

#[derive(Clone, Copy, Debug)]
enum Way {
    /// A page is not in the TLB; go on at `at` when it is.
    Miss {
        write: bool,
        size: u32,
    },
    /// Go on at pc, and let the jump at `at` do so from now on.
    Link,
    /// Go on at pc
    Go,
    /// Go on at State::target
    Dispatch,
    /// The emulator takes the instruction.
    One,
    Syscall,
    Str,
}
#[derive(Clone, Copy)]
struct Site {
    way: Way,
    pc: u64,
    at: usize,
}

/// A host operand
#[derive(Clone, Copy, Debug)]
enum M {
    R(u8),
    /// [reg + disp]
    B(u8, i32),
    /// [rsp + disp], the state
    S(i32),
    /// [rsp + reg * 2^scale + disp]
    X(u8, u8, i32),
}

const R10: u8 = 10;
const R11: u8 = 11;
/// The guest's rsp
const SP: u8 = 15;

/// The host register of a guest register; r10, r11 and r15 have none.
fn home(g: u8) -> Option<u8> {
    match g {
        4 => Some(SP),
        10 | 11 | 15 => None,
        _ => Some(g),
    }
}
fn kept(g: u8) -> i32 {
    match g {
        10 => st!(r10),
        11 => st!(r11),
        _ => st!(r15),
    }
}

enum Cold {
    Miss {
        stack: bool,
        write: bool,
        size: u32,
        saved: bool,
        back: usize,
        redo: usize,
        pc: u64,
    },
    Site(u32),
    /// A jump back: look whether to stop, then go.
    Back {
        to: u64,
        live: bool,
    },
    /// A jump out of the page
    Far(u64, bool),
}

struct Asm<'a> {
    c: Vec<u8>,
    base: usize,
    /// The code seldom run, which has a place of its own
    hot: Vec<u8>,
    hot_base: usize,
    cold_base: usize,
    /// Where the state is from rsp
    bias: i32,
    pc: u64,
    risky: Vec<(u32, u32)>,
    arena: usize,
    slow: &'a [usize; 48],
    again: usize,
    sites: &'a mut Vec<Site>,
    cold: Vec<(usize, Cold)>,
    page: &'a [u8],
    vpage: u64,
    /// Code there is in this page already
    known: &'a HashMap<u16, usize>,
    starts: HashMap<u64, usize>,
}

impl Asm<'_> {
    fn b(&mut self, b: &[u8]) {
        self.c.extend_from_slice(b);
    }
    fn i32(&mut self, v: i32) {
        self.c.extend_from_slice(&v.to_le_bytes());
    }

    /// Everything after the opcode; `reg` and the operand are host registers.
    fn tail(&mut self, reg: u8, m: M) {
        let r = (reg & 7) << 3;
        match m {
            M::R(n) => self.c.push(0xc0 | r | n & 7),
            M::B(base, disp) => {
                let b = base & 7;
                let mode = if disp == 0 && b != 5 {
                    0
                } else if disp as i8 as i32 == disp {
                    0x40
                } else {
                    0x80
                };
                self.c.push(mode | r | b);
                if b == 4 {
                    self.c.push(0x24);
                }
                match mode {
                    0 => {}
                    0x40 => self.c.push(disp as u8),
                    _ => self.i32(disp),
                }
            }
            M::S(disp) => {
                let disp = disp + self.bias;
                if disp as i8 as i32 == disp {
                    self.b(&[0x44 | r, 0x24, disp as u8]);
                } else {
                    self.b(&[0x84 | r, 0x24]);
                    self.i32(disp);
                }
            }
            M::X(index, scale, disp) => {
                self.b(&[0x84 | r, scale << 6 | (index & 7) << 3 | 4]);
                self.i32(disp + self.bias);
            }
        }
    }
    fn rex(&self, w: bool, reg: u8, m: M) -> u8 {
        let (x, b) = match m {
            M::R(n) => (0, n >> 3),
            M::B(n, _) => (0, n >> 3),
            M::S(_) => (0, 0),
            M::X(n, _, _) => (n >> 3, 0),
        };
        0x40 | (w as u8) << 3 | (reg >> 3) << 2 | x << 1 | b
    }
    /// An instruction of the translator's own
    fn op(&mut self, w: bool, op: &[u8], reg: u8, m: M) {
        let rex = self.rex(w, reg, m);
        if rex != 0x40 {
            self.c.push(rex);
        }
        self.b(op);
        self.tail(reg, m);
    }
    fn load(&mut self, reg: u8, m: M) {
        self.op(true, &[0x8b], reg, m);
    }
    fn store(&mut self, reg: u8, m: M) {
        self.op(true, &[0x89], reg, m);
    }
    /// The 81 group: 7 cmp, 4 and, 6 xor
    fn alui(&mut self, w: bool, digit: u8, m: M, v: i32) {
        self.op(w, &[0x81], digit, m);
        self.i32(v);
    }
    fn mov_imm(&mut self, reg: u8, v: u64) {
        if v >> 32 == 0 {
            if reg >= 8 {
                self.c.push(0x41);
            }
            self.c.push(0xb8 | reg & 7);
            self.i32(v as i32);
        } else if v as i32 as i64 as u64 == v {
            self.op(true, &[0xc7], 0, M::R(reg));
            self.i32(v as i32);
        } else {
            self.b(&[0x48 | reg >> 3, 0xb8 | reg & 7]);
            self.b(&v.to_le_bytes());
        }
    }
    fn jcc_cold(&mut self, cc: u8, cold: Cold) {
        self.b(&[0x0f, 0x80 | cc]);
        self.hole(cold);
    }
    fn jmp_cold(&mut self, cold: Cold) {
        self.c.push(0xe9);
        self.hole(cold);
    }
    fn hole(&mut self, cold: Cold) {
        self.cold.push((self.c.len(), cold));
        self.i32(0);
    }
    fn to_here(&mut self, at: usize) {
        let d = (self.c.len() - at - 4) as i32;
        self.c[at..at + 4].copy_from_slice(&d.to_le_bytes());
    }
    fn to_cold(&mut self) {
        if self.base == self.hot_base {
            self.hot = std::mem::take(&mut self.c);
            self.base = self.cold_base;
        }
    }
    fn from_hot(&mut self, at: usize) {
        let d = (self.base + self.c.len()) as i64 - (self.hot_base + at + 4) as i64;
        self.hot[at..at + 4].copy_from_slice(&(d as i32).to_le_bytes());
    }
    fn jump_abs(&mut self, to: usize) {
        let from = self.base + self.c.len() + 4;
        self.i32((to as i64 - from as i64) as i32);
    }
    fn site(&mut self, way: Way, pc: u64, at: usize) -> u32 {
        self.sites.push(Site { way, pc, at });
        self.sites.len() as u32 - 1
    }
    fn leave(&mut self, site: u32) {
        self.op(false, &[0xc7], 0, M::S(st!(site)));
        self.i32(site as i32);
        self.c.push(0xe9);
        self.jump_abs(pocketbox_x86_exit as *const () as usize);
    }

    fn save_flags(&mut self) {
        self.store(0, M::S(st!(rax)));
        self.b(&[0x9f, 0x0f, 0x90, 0xc0]); // lahf; seto al
        self.store(0, M::S(st!(tmp)));
        self.load(0, M::S(st!(rax)));
    }
    fn restore_flags(&mut self) {
        self.store(0, M::S(st!(rax)));
        self.load(0, M::S(st!(tmp)));
        self.b(&[0x04, 0x7f, 0x9e]); // add al, 127; sahf
        self.load(0, M::S(st!(rax)));
    }

    /// r10 has a guest address: makes it the host's. r11 is lost.
    fn check(&mut self, pc: u64, write: bool, size: u32, stack: bool, live: bool, redo: usize) {
        if live {
            self.save_flags();
        }
        let limit = 4096 - size as i32;
        if stack {
            let e = st!(stack);
            self.op(true, &[0x33], R10, M::S(e + 8 * write as i32));
            self.alui(true, 7, M::R(R10), limit);
        } else {
            self.lookup(write);
            self.alui(true, 7, M::R(R10), limit);
        }
        self.b(&[0x0f, 0x87]);
        let at = self.c.len();
        self.i32(0);
        if stack {
            self.op(true, &[0x03], R10, M::S(st!(stack) + 16));
        } else {
            self.op(true, &[0x03], R10, M::X(R11, 0, st!(tlb) + 16));
        }
        let back = self.c.len();
        self.cold.push((
            at,
            Cold::Miss {
                stack,
                write,
                size,
                saved: live,
                back,
                redo,
                pc,
            },
        ));
        if live {
            self.restore_flags();
        }
    }
    /// The entry r11 is at becomes the one for the stack.
    fn now_stack(&mut self, table: i32) {
        self.store(0, M::S(st!(rax)));
        for k in [0, 8, 16] {
            self.load(0, M::X(R11, 0, table + k));
            self.store(0, M::S(st!(stack) + k));
        }
        self.load(0, M::S(st!(rax)));
    }
    /// What accesses do that did not find their page at once, called by them: returns when it is
    /// found, and 5 bytes further if not.
    fn slow_way(&mut self, stack: bool, write: bool, size: u32, saved: bool) {
        self.bias = 8;
        if stack {
            // Another page of the stack: the TLB may have it.
            self.op(true, &[0x33], R10, M::S(st!(stack) + 8 * write as i32));
            self.lookup(write);
            self.alui(true, 7, M::R(R10), 4096 - size as i32);
            self.b(&[0x0f, 0x87]);
            let miss = self.c.len();
            self.i32(0);
            self.op(true, &[0x03], R10, M::X(R11, 0, st!(tlb) + 16));
            self.now_stack(st!(tlb));
            self.c.push(0xc3);
            self.to_here(miss);
        }
        let kind = 8 * write as i32;
        self.op(true, &[0x33], R10, M::X(R11, 0, st!(tlb) + kind));
        // (va >> 13 ^ va) >> 7
        self.op(true, &[0x8b], R11, M::R(R10));
        self.op(true, &[0xc1], 5, M::R(R11));
        self.c.push(13);
        self.op(false, &[0x33], R11, M::R(R10));
        self.op(false, &[0xc1], 5, M::R(R11));
        self.c.push(7);
        self.alui(false, 4, M::R(R11), TLB_MASK);
        self.op(true, &[0x33], R10, M::X(R11, 0, st!(tlb2) + kind));
        self.alui(true, 7, M::R(R10), 4096 - size as i32);
        self.b(&[0x0f, 0x87]);
        let miss = self.c.len();
        self.i32(0);
        self.op(true, &[0x03], R10, M::X(R11, 0, st!(tlb2) + 16));
        if stack {
            self.now_stack(st!(tlb2));
        }
        self.c.push(0xc3);
        self.to_here(miss);
        self.op(true, &[0x33], R10, M::X(R11, 0, st!(tlb2) + kind));
        self.store(R10, M::S(st!(target)));
        self.b(&[0x48, 0x83, 0x04, 0x24, 5]); // add [rsp], 5
        if saved {
            self.restore_flags();
        }
        self.c.push(0xc3);
        self.bias = 0;
    }
    fn lookup(&mut self, write: bool) {
        self.op(false, &[0x8b], R11, M::R(R10));
        self.op(false, &[0xc1], 5, M::R(R11));
        self.c.push(7);
        self.alui(false, 4, M::R(R11), TLB_MASK);
        self.op(
            true,
            &[0x33],
            R10,
            M::X(R11, 0, st!(tlb) + 8 * write as i32),
        );
    }

    /// The guest register in a host register: its own, or loaded into `spare`.
    fn guest(&mut self, g: u8, spare: u8) -> u8 {
        home(g).unwrap_or_else(|| {
            self.load(spare, M::S(kept(g)));
            spare
        })
    }
    fn set_guest(&mut self, g: u8, from: u8) {
        match home(g) {
            Some(h) => self.store(from, M::R(h)),
            None => self.store(from, M::S(kept(g))),
        }
    }

    /// lea of the instruction's memory operand, without its segment
    fn lea(&mut self, i: &Insn, next: u64, to: u8, w: bool) {
        let (base, index, scale) = i.address();
        if base == 0xfe {
            return self.mov_imm(to, trim(next.wrapping_add(i.disp as i64 as u64), w));
        }
        if base == 0xff && index == 0xff {
            return self.mov_imm(to, trim(i.disp as i64 as u64, w));
        }
        let index = (index != 0xff).then(|| self.guest(index, R11));
        let base = (base != 0xff).then(|| self.guest(base, R10));
        let rex = 0x40
            | (w as u8) << 3
            | (to >> 3) << 2
            | (index.unwrap_or(0) >> 3) << 1
            | base.unwrap_or(0) >> 3;
        self.b(&[rex, 0x8d]);
        let r = (to & 7) << 3;
        match (base, index) {
            (Some(b), None) => {
                // tail() would leave out a displacement of 0, as wanted
                self.tail(to, M::B(b, i.disp));
            }
            (Some(b), Some(x)) => {
                let small = i.disp as i8 as i32 == i.disp;
                let mode = if i.disp == 0 && b & 7 != 5 {
                    0
                } else if small {
                    0x40
                } else {
                    0x80
                };
                self.b(&[mode | r | 4, scale << 6 | (x & 7) << 3 | b & 7]);
                match mode {
                    0 => {}
                    0x40 => self.c.push(i.disp as u8),
                    _ => self.i32(i.disp),
                }
            }
            (None, x) => {
                self.b(&[r | 4, scale << 6 | (x.unwrap() & 7) << 3 | 5]);
                self.i32(i.disp);
            }
        }
    }

    /// Leaves the host address of the memory operand in r10.
    fn operand(&mut self, i: &Insn, w: &What, pc: u64, live: bool) {
        let redo = self.c.len();
        let (base, index, _) = i.address();
        self.lea(i, pc + i.len as u64, R10, true);
        if i.seg != 0 {
            if live {
                // add without the flags: lea r10, [r10 + r11]
                let at = if i.seg == 0x64 { st!(fs) } else { st!(gs) };
                self.load(R11, M::S(at));
                self.b(&[0x4f, 0x8d, 0x14, 0x1a]);
            } else {
                let at = if i.seg == 0x64 { st!(fs) } else { st!(gs) };
                self.op(true, &[0x03], R10, M::S(at));
            }
        }
        let stack = base == 4 && index == 0xff && i.seg == 0;
        self.check(pc, w.access == Access::Write, w.size, stack, live, redo);
    }

    /// Checks [guest rsp + d] and leaves the host address in r10.
    fn stack(&mut self, pc: u64, d: i32, write: bool, live: bool, redo: usize) {
        self.op(true, &[0x8d], R10, M::B(SP, d));
        self.check(pc, write, 8, true, live, redo);
    }
    fn add_sp(&mut self, d: i32) {
        self.op(true, &[0x8d], SP, M::B(SP, d));
    }

    /// The instruction itself, with its general registers where they are for the host.
    fn plain(&mut self, i: &Insn, w: &What, mem: Option<M>) -> bool {
        let reg_g = (i.has_modrm && w.reg).then(|| i.reg());
        let rm_g = (i.has_modrm && mem.is_none() && w.rm).then(|| i.rm());
        let v_g = w.v.then_some(i.vvvv);
        // ah, ch, dh, bh: only without a REX prefix
        let high = i.rex == 0
            && !i.vex
            && (w.byte_reg && reg_g.is_some_and(|g| g >= 4)
                || w.byte_rm && rm_g.is_some_and(|g| g >= 4));
        let mut spare = [(0xff, R11), (0xff, if mem.is_some() { 0xff } else { R10 })];
        let mut place = |g: Option<u8>| -> Option<Option<u8>> {
            let Some(g) = g else { return Some(None) };
            if let Some(h) = home(g) {
                return Some(Some(h));
            }
            for s in &mut spare {
                if s.0 == g || s.0 == 0xff && s.1 != 0xff {
                    s.0 = g;
                    return Some(Some(s.1));
                }
            }
            None
        };
        let byte = |x: bool, g: Option<u8>| high && x && g.is_some_and(|g| g >= 4);
        let reg = if byte(w.byte_reg, reg_g) {
            reg_g
        } else {
            match place(reg_g) {
                Some(r) => r,
                None => return false,
            }
        };
        let rm = if byte(w.byte_rm, rm_g) {
            rm_g
        } else {
            match place(rm_g) {
                Some(r) => r,
                None => return false,
            }
        };
        let Some(v) = place(v_g) else { return false };
        if high && (reg.is_some_and(|r| r >= 8) || rm.is_some_and(|r| r >= 8)) {
            return false;
        }
        for &(g, h) in &spare {
            if g != 0xff {
                self.load(h, M::S(kept(g)));
            }
        }
        if mem.is_some() && w.size >= 16 {
            let site = self.site(Way::One, self.pc, 0);
            let at = self.base + self.c.len() - self.arena;
            self.risky.push((at as u32, site));
        }
        let reg = reg.unwrap_or(i.reg());
        let m = mem.unwrap_or(M::R(rm.unwrap_or(i.rm())));
        if i.lock {
            self.c.push(0xf0);
        }
        if i.vex {
            let rex = self.rex(i.w(), reg, m);
            let v = v.unwrap_or(i.vvvv);
            let pp = match (i.osz, i.rep) {
                (true, _) => 1,
                (_, 0xf3) => 2,
                (_, 0xf2) => 3,
                _ => 0,
            };
            self.b(&[
                0xc4,
                (!rex & 7) << 5 | i.map,
                (i.w() as u8) << 7 | (!v & 15) << 3 | (i.l as u8) << 2 | pp,
                i.op,
            ]);
        } else {
            if i.osz {
                self.c.push(0x66);
            }
            if i.rep != 0 {
                self.c.push(i.rep);
            }
            let rex = if i.has_modrm {
                self.rex(i.w(), reg, m)
            } else {
                0x40 | i.rex
            };
            if rex != 0x40 || i.rex != 0 {
                self.c.push(rex);
            }
            match i.map {
                0 => {}
                1 => self.c.push(0x0f),
                2 => self.b(&[0x0f, 0x38]),
                _ => self.b(&[0x0f, 0x3a]),
            }
            self.c.push(i.op);
        }
        if i.has_modrm {
            self.tail(reg, m);
        }
        let imm = i.imm.to_le_bytes();
        self.b(&imm[..i.imm_len as usize]);
        // Of these, one that was only read is stored for nothing.
        let out = w.reg_out || w.rm_out || w.v;
        for &(g, h) in &spare {
            if g != 0xff && out {
                self.store(h, M::S(kept(g)));
            }
        }
        true
    }

    /// Goes to a guest address known now. `cc`: if that.
    fn go(&mut self, cc: Option<u8>, from: u64, to: u64) {
        self.go_with(cc, from, to, true)
    }
    /// `live`: whether another page may want the flags
    fn go_with(&mut self, cc: Option<u8>, from: u64, to: u64, live: bool) {
        let cold = if to & !0xfff != self.vpage {
            Cold::Far(to, live)
        } else if to <= from {
            Cold::Back {
                to,
                live: self.live_at(to) != 0,
            }
        } else {
            Cold::Site(0)
        };
        let at = self.c.len() + if cc.is_some() { 2 } else { 1 };
        if let Cold::Site(_) = cold {
            let known = self
                .known
                .get(&(to as u16 & 0xfff))
                .copied()
                .or_else(|| self.starts.get(&to).map(|o| self.base + o));
            match cc {
                Some(cc) => self.b(&[0x0f, 0x80 | cc]),
                None => self.c.push(0xe9),
            }
            if let Some(known) = known {
                return self.jump_abs(known);
            }
            let site = self.site(Way::Link, to, self.base + at);
            return self.hole(Cold::Site(site));
        }
        match (cc, cold) {
            (Some(cc), cold) => self.jcc_cold(cc, cold),
            (None, Cold::Far(to, live)) => self.far(to, live),
            (None, cold) => self.jmp_cold(cold),
        }
    }
    /// The block there may be another one, which has no use for the flags but spoils them:
    /// it takes them from where they are saved here.
    fn far(&mut self, to: u64, live: bool) {
        if live {
            self.save_flags();
        }
        self.mov_imm(R10, to);
        self.op(
            false,
            &[0xff],
            4,
            M::S(st!(jumps) + 8 * (to & 0xffff) as i32),
        );
    }
    /// To the address in r10
    fn indirect(&mut self) {
        self.b(&[0x45, 0x0f, 0xb7, 0xda]); // movzx r11d, r10w
        self.op(false, &[0xff], 4, M::X(R11, 3, st!(jumps)));
    }

    /// The flags the code at pc needs from before it, as far as can be seen.
    fn live_at(&self, mut pc: u64) -> u8 {
        let mut open = ALL;
        for _ in 0..16 {
            if pc & !0xfff != self.vpage {
                return open;
            }
            let Some(i) = decode(&self.page[(pc & 0xfff) as usize..]) else {
                return open;
            };
            let w = what(&i, sha());
            if w.reads & open != 0 {
                return open;
            }
            open &= !w.writes;
            if open == 0 {
                return 0;
            }
            match w.kind {
                Kind::Call | Kind::CallInd | Kind::Ret => return 0,
                Kind::JumpInd => return if through_table(&i) { 0 } else { open },
                Kind::Cond | Kind::Count | Kind::Other | Kind::Syscall => return open,
                Kind::Jump => pc = pc.wrapping_add(i.len as u64).wrapping_add(i.imm as u64),
                _ => pc += i.len as u64,
            }
        }
        open
    }

    fn block(&mut self, start: u64) -> (usize, usize) {
        let mut list = Vec::new();
        let mut pc = start;
        let mut cut = false;
        loop {
            let Some(i) = decode(&self.page[(pc & 0xfff) as usize..]) else {
                cut = true;
                break;
            };
            let w = what(&i, sha());
            list.push((pc, i, w));
            pc = pc.wrapping_add(i.len as u64);
            if matches!(
                w.kind,
                Kind::Other
                    | Kind::Call
                    | Kind::CallInd
                    | Kind::Ret
                    | Kind::Jump
                    | Kind::JumpInd
                    | Kind::Syscall
                    | Kind::Str
            ) {
                break;
            }
            if list.len() == 64 || pc & !0xfff != self.vpage {
                break;
            }
        }
        // What each instruction leaves needed
        let mut live = vec![0u8; list.len() + 1];
        let last = list.last().map(|l| l.2.kind);
        live[list.len()] = match last {
            Some(Kind::Call | Kind::CallInd | Kind::Ret) => 0,
            Some(Kind::JumpInd) if through_table(&list[list.len() - 1].1) => 0,
            Some(Kind::JumpInd) => ALL,
            Some(Kind::Jump) => {
                let (at, i, _) = list[list.len() - 1];
                let to = at.wrapping_add(i.len as u64).wrapping_add(i.imm as u64);
                self.live_at(to)
            }
            _ if cut => ALL,
            _ => self.live_at(pc),
        };
        for n in (0..list.len()).rev() {
            let (at, i, w) = &list[n];
            let mut l = live[n + 1] & !w.writes | w.reads;
            if matches!(w.kind, Kind::Cond | Kind::Count) {
                l |= self.live_at(at.wrapping_add(i.len as u64).wrapping_add(i.imm as u64));
            }
            live[n] = l;
        }

        // The way in from other pages: r10 has the address that was meant.
        let entry = self.c.len();
        if live[0] != 0 {
            self.save_flags();
        }
        self.b(&[0x4c, 0x3b, 0x15]); // cmp r10, [rip + ..]
        let constant = self.c.len();
        self.i32(0);
        self.b(&[0x0f, 0x85]);
        let wrong = self.c.len();
        self.i32(0);
        self.alui(false, 7, M::S(st!(stop)), 0);
        self.b(&[0x0f, 0x85]);
        let stop = self.c.len();
        self.i32(0);
        if live[0] != 0 {
            self.restore_flags();
        }
        let body = self.c.len();
        self.starts.insert(start, body);

        let mut done = false;
        for (n, (at, i, w)) in list.iter().enumerate() {
            let (at, next) = (*at, at.wrapping_add(i.len as u64));
            let keep = live[n + 1] | w.reads;
            // Those the instruction itself does not overwrite, or needs
            let live = (live[n + 1] & !w.writes | w.reads) != 0;
            if !self.one(at, next, i, w, live, keep != 0) {
                let site = self.site(Way::One, at, 0);
                self.leave(site);
                done = true;
                break;
            }
            done = matches!(
                w.kind,
                Kind::Call
                    | Kind::CallInd
                    | Kind::Ret
                    | Kind::Jump
                    | Kind::JumpInd
                    | Kind::Syscall
                    | Kind::Str
            );
        }
        if !done {
            if cut {
                let site = self.site(Way::One, pc, 0);
                self.leave(site);
            } else {
                self.go(None, start, pc);
            }
        }

        // First what is run often, then the rest in its own place
        let (near, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.cold)
            .into_iter()
            .partition(|c| matches!(c.1, Cold::Back { .. } | Cold::Far(..)));
        let near_len = near.len();
        for (n, (at, cold)) in near.into_iter().chain(rest).enumerate() {
            if n == near_len {
                self.to_cold();
            }
            if n < near_len {
                self.to_here(at);
            } else {
                self.from_hot(at);
            }
            match cold {
                Cold::Site(site) => self.leave(site),
                Cold::Far(to, live) => self.far(to, live),
                Cold::Back { to, live } => {
                    if live {
                        self.save_flags();
                    }
                    self.alui(false, 7, M::S(st!(stop)), 0);
                    self.b(&[0x0f, 0x85]);
                    let stop = self.c.len();
                    self.i32(0);
                    if live {
                        self.restore_flags();
                    }
                    self.c.push(0xe9);
                    let known = self
                        .known
                        .get(&(to as u16 & 0xfff))
                        .copied()
                        .or_else(|| self.starts.get(&to).map(|o| self.base + o));
                    match known {
                        Some(known) => self.jump_abs(known),
                        None => {
                            let site = self.site(Way::Link, to, self.base + self.c.len());
                            self.i32(0);
                            self.leave(site);
                        }
                    }
                    self.to_here(stop);
                    if live {
                        self.restore_flags();
                    }
                    let site = self.site(Way::Go, to, 0);
                    self.leave(site);
                }
                Cold::Miss {
                    stack,
                    write,
                    size,
                    saved,
                    back,
                    redo,
                    pc,
                } => {
                    self.c.push(0xe8);
                    self.jump_abs(self.slow[slow(stack, write, size, saved)]);
                    self.c.push(0xe9);
                    self.jump_abs(self.hot_base + back);
                    let site = self.site(Way::Miss { write, size }, pc, self.hot_base + redo);
                    self.leave(site);
                }
            }
        }
        self.to_cold();
        self.from_hot(wrong);
        self.c.push(0xe9);
        self.jump_abs(self.again);
        self.from_hot(stop);
        self.restore_flags();
        let site = self.site(Way::Go, start, 0);
        self.leave(site);
        self.from_hot(constant);
        self.b(&start.to_le_bytes());
        (entry, body)
    }

    /// One instruction. False: it is the emulator's.
    fn one(&mut self, pc: u64, next: u64, i: &Insn, w: &What, live: bool, _keep: bool) -> bool {
        let mem = i.has_modrm && !i.is_reg();
        let redo = self.c.len();
        self.pc = pc;
        match w.kind {
            Kind::Other => return false,
            Kind::Nothing | Kind::Cld => {}
            Kind::Std => return false,
            Kind::Plain => {
                if mem && w.access != Access::None {
                    self.operand(i, w, pc, live);
                    if w.byte_reg && i.rex == 0 && i.digit() >= 4 {
                        // ah, ch, dh, bh cannot be named beside r10: with their halves swapped
                        let low = i.digit() - 4;
                        let (hi, lo) = (0xc0 | low << 3 | low + 4, low);
                        self.b(&[0x86, hi]);
                        self.op(false, &[i.op], lo, M::B(R10, 0));
                        self.b(&[0x86, hi]);
                    } else if !self.plain(i, w, Some(M::B(R10, 0))) {
                        self.c.truncate(redo);
                        self.cold.retain(|c| c.0 < redo);
                        return false;
                    }
                } else {
                    if mem {
                        return false;
                    }
                    if !self.plain(i, w, None) {
                        self.c.truncate(redo);
                        return false;
                    }
                }
            }
            Kind::Lea => {
                let to = home(i.reg()).unwrap_or(R10);
                if i.osz && !i.w() {
                    // 16 bits: only those of the register change
                    self.lea(i, next, R10, true);
                    let from = self.guest(i.reg(), R11);
                    self.b(&[0x66]);
                    self.op(false, &[0x89], R10, M::R(from));
                    if home(i.reg()).is_none() {
                        self.store(from, M::S(kept(i.reg())));
                    }
                } else {
                    self.lea(i, next, to, i.w());
                    if home(i.reg()).is_none() {
                        self.store(R10, M::S(kept(i.reg())));
                    }
                }
            }
            Kind::Push => {
                self.stack(pc, -8, true, live, redo);
                let from = self.guest(i.op & 7 | (i.rex & 1) << 3, R11);
                self.store(from, M::B(R10, 0));
                self.add_sp(-8);
            }
            Kind::PushImm => {
                self.stack(pc, -8, true, live, redo);
                self.op(true, &[0xc7], 0, M::B(R10, 0));
                self.i32(i.imm as i32);
                self.add_sp(-8);
            }
            Kind::PushMem => {
                self.operand(i, w, pc, live);
                self.load(R11, M::B(R10, 0));
                self.store(R11, M::S(st!(host_rsp) + 8)); // `resume`, free while code runs
                self.stack(pc, -8, true, live, redo);
                self.load(R11, M::S(st!(host_rsp) + 8));
                self.store(R11, M::B(R10, 0));
                self.add_sp(-8);
            }
            Kind::Pop => {
                self.stack(pc, 0, false, live, redo);
                let g = i.op & 7 | (i.rex & 1) << 3;
                self.load(R11, M::B(R10, 0));
                self.add_sp(8);
                self.set_guest(g, R11);
            }
            Kind::Leave => {
                self.op(true, &[0x8d], R10, M::B(5, 0));
                self.check(pc, false, 8, true, live, redo);
                self.op(true, &[0x8d], SP, M::B(5, 8));
                self.load(5, M::B(R10, 0));
            }
            Kind::Call => {
                self.stack(pc, -8, true, live, redo);
                self.mov_imm(R11, next);
                self.store(R11, M::B(R10, 0));
                self.add_sp(-8);
                self.go_with(None, pc, next.wrapping_add(i.imm as u64), false);
            }
            Kind::CallInd | Kind::JumpInd => {
                if mem {
                    self.operand(i, w, pc, live);
                    self.load(R10, M::B(R10, 0));
                } else {
                    let g = self.guest(i.rm(), R10);
                    if g != R10 {
                        self.store(g, M::R(R10));
                    }
                }
                if w.kind == Kind::CallInd {
                    self.store(R10, M::S(st!(resume)));
                    self.stack(pc, -8, true, live, redo);
                    self.mov_imm(R11, next);
                    self.store(R11, M::B(R10, 0));
                    self.add_sp(-8);
                    self.load(R10, M::S(st!(resume)));
                }
                if w.kind == Kind::JumpInd && !through_table(i) {
                    self.save_flags();
                }
                self.indirect();
            }
            Kind::Ret => {
                self.stack(pc, 0, false, live, redo);
                self.load(R10, M::B(R10, 0));
                self.add_sp(8 + (i.imm as i32 & 0xffff));
                self.indirect();
            }
            Kind::Jump => self.go(None, pc, next.wrapping_add(i.imm as u64)),
            Kind::Cond => self.go(Some(i.op & 15), pc, next.wrapping_add(i.imm as u64)),
            Kind::Count => {
                if i.op == 0xe2 {
                    self.op(true, &[0x8d], 1, M::B(1, -1));
                }
                if i.op == 0xe3 {
                    self.b(&[0xe3, 5]); // jrcxz over the next jump
                    self.b(&[0xe9]);
                    let not = self.c.len();
                    self.i32(0);
                    self.go(None, pc, next.wrapping_add(i.imm as u64));
                    self.to_here(not);
                } else {
                    self.b(&[0xe3, 2, 0xeb, 5]);
                    self.b(&[0xe9]);
                    let not = self.c.len();
                    self.i32(0);
                    self.go(None, pc, next.wrapping_add(i.imm as u64));
                    self.to_here(not);
                }
            }
            Kind::Div => {
                if mem {
                    self.operand(i, w, pc, live);
                    self.op(i.w(), &[0x8b], R10, M::B(R10, 0));
                } else {
                    let g = self.guest(i.rm(), R10);
                    self.op(i.w(), &[0x8b], R10, M::R(g));
                }
                // The division must not fault here.
                let one = self.site(Way::One, pc, 0);
                if i.digit() == 6 {
                    self.op(i.w(), &[0x3b], 2, M::R(R10));
                    self.jcc_cold(3, Cold::Site(one));
                } else {
                    self.op(i.w(), &[0x8b], R11, M::R(0));
                    self.op(i.w(), &[0xc1], 7, M::R(R11));
                    self.c.push(if i.w() { 63 } else { 31 });
                    self.op(i.w(), &[0x3b], R11, M::R(2));
                    self.jcc_cold(5, Cold::Site(one));
                    self.op(i.w(), &[0x8d], R11, M::B(R10, 1));
                    self.alui(i.w(), 7, M::R(R11), 1);
                    self.jcc_cold(6, Cold::Site(one));
                }
                self.op(i.w(), &[0xf7], i.digit(), M::R(R10));
            }
            Kind::MovImm => {
                let g = i.op & 7 | (i.rex & 1) << 3;
                if i.op < 0xb8 {
                    if i.rex == 0 {
                        self.b(&[i.op, i.imm as u8]);
                    } else {
                        let h = self.guest(g, R11);
                        self.b(&[0x40 | h >> 3, 0xb0 | h & 7, i.imm as u8]);
                        if home(g).is_none() {
                            self.store(h, M::S(kept(g)));
                        }
                    }
                } else if i.osz && !i.w() {
                    let h = self.guest(g, R11);
                    self.b(&[0x66, 0x40 | h >> 3, 0xb8 | h & 7]);
                    self.b(&(i.imm as u16).to_le_bytes());
                    if home(g).is_none() {
                        self.store(h, M::S(kept(g)));
                    }
                } else {
                    let h = home(g).unwrap_or(R11);
                    self.mov_imm(h, trim(i.imm as u64, i.w()));
                    if home(g).is_none() {
                        self.store(h, M::S(kept(g)));
                    }
                }
            }
            Kind::Swap => {
                let g = i.op & 7 | (i.rex & 1) << 3;
                let h = self.guest(g, R11);
                self.b(&[0x40 | i.rex & 8 | h >> 3, 0x0f, 0xc8 | h & 7]);
                if home(g).is_none() {
                    self.store(h, M::S(kept(g)));
                }
            }
            Kind::Xchg => {
                let g = i.op & 7 | (i.rex & 1) << 3;
                let h = self.guest(g, R11);
                if i.osz && !i.w() {
                    self.c.push(0x66);
                }
                self.op(i.w(), &[0x87], 0, M::R(h));
                if home(g).is_none() {
                    self.store(h, M::S(kept(g)));
                }
            }
            Kind::Str => {
                let unit = if i.op & 1 == 0 { 1 } else { i.size() as i32 };
                let scale = unit.trailing_zeros() as u8;
                let copy = i.op < 0xa8;
                let slow = self.site(Way::Str, pc, 0);
                let mut holes = Vec::new();
                if i.rep != 0 {
                    // All of it in one page?
                    self.save_flags();
                    self.alui(true, 7, M::R(1), 4096);
                    self.b(&[0x0f, 0x87]);
                    holes.push(self.c.len());
                    self.i32(0);
                    for g in if copy { &[7u8, 6][..] } else { &[7][..] } {
                        // lea r10, [g + rcx * unit - 1]
                        self.b(&[0x4c, 0x8d, 0x54, scale << 6 | 1 << 3 | g, 0xff]);
                        self.op(true, &[0x33], R10, M::R(*g));
                        self.alui(true, 7, M::R(R10), 4096);
                        self.b(&[0x0f, 0x83]);
                        holes.push(self.c.len());
                        self.i32(0);
                    }
                    self.restore_flags();
                }
                self.load(R10, M::R(7));
                self.check(pc, true, unit as u32, false, true, redo);
                if copy {
                    self.store(R10, M::S(st!(other)));
                    self.load(R10, M::R(6));
                    self.check(pc, false, unit as u32, false, true, redo);
                    self.op(true, &[0x87], R10, M::R(6));
                    self.load(R11, M::R(7));
                    self.load(7, M::S(st!(other)));
                } else {
                    self.load(R11, M::R(7));
                    self.load(7, M::R(R10));
                }
                if i.rep != 0 {
                    // lea r11, [r11 + rcx * unit], and r10
                    self.b(&[0x4d, 0x8d, 0x1c, scale << 6 | 1 << 3 | 3]);
                    if copy {
                        self.b(&[0x4d, 0x8d, 0x14, scale << 6 | 1 << 3 | 2]);
                    }
                    self.c.push(0xf3);
                } else {
                    self.op(true, &[0x8d], R11, M::B(R11, unit));
                    if copy {
                        self.op(true, &[0x8d], R10, M::B(R10, unit));
                    }
                }
                if unit == 2 {
                    self.c.push(0x66);
                }
                if unit == 8 {
                    self.c.push(0x48);
                }
                self.c.push(i.op);
                self.store(R11, M::R(7));
                if copy {
                    self.store(R10, M::R(6));
                }
                self.go(None, pc, next);
                for h in holes {
                    self.to_here(h);
                }
                if i.rep != 0 {
                    self.restore_flags();
                    self.leave(slow);
                }
                let _ = slow;
            }
            Kind::Rdtsc => {
                self.b(&[0x0f, 0x31]);
            }
            Kind::Syscall => {
                let site = self.site(Way::Syscall, pc, 0);
                self.leave(site);
            }
        }
        let _ = condition;
        true
    }
}

/// jmp [rip + ..]: a call to a library on its way
fn through_table(i: &Insn) -> bool {
    !i.is_reg() && i.address().0 == 0xfe
}

fn trim(v: u64, w: bool) -> u64 {
    if w { v } else { v as u32 as u64 }
}

fn sha() -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| std::arch::is_x86_feature_detected!("sha"))
}
pub fn supported() -> bool {
    use std::arch::is_x86_feature_detected as has;
    has!("avx2") && has!("fma") && has!("bmi1") && has!("bmi2") && has!("lzcnt") && has!("aes")
}

/// Memory and faults, which every system has its own way for
mod sys {
    #[cfg(unix)]
    pub unsafe fn reserve(at: usize, len: usize, code: bool) -> *mut u8 {
        let prot = libc::PROT_READ | libc::PROT_WRITE | if code { libc::PROT_EXEC } else { 0 };
        let there = if at != 0 {
            libc::MAP_FIXED_NOREPLACE
        } else {
            0
        };
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | there;
        unsafe {
            let p = libc::mmap(at as *mut _, len, prot, flags, -1, 0);
            if p == libc::MAP_FAILED {
                return std::ptr::null_mut();
            }
            if code {
                libc::madvise(p, len, libc::MADV_HUGEPAGE);
            }
            p.cast()
        }
    }
    /// Makes a part of what was reserved usable.
    #[cfg(unix)]
    pub unsafe fn commit(_: *mut u8, _: usize, _: bool) {}

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(at: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        fn AddVectoredExceptionHandler(
            first: u32,
            f: unsafe extern "system" fn(*mut Pointers) -> i32,
        ) -> *mut u8;
    }
    #[cfg(windows)]
    pub unsafe fn reserve(at: usize, len: usize, code: bool) -> *mut u8 {
        unsafe { VirtualAlloc(at as *mut u8, len, 0x2000, if code { 0x40 } else { 4 }) }
    }
    #[cfg(windows)]
    pub unsafe fn commit(at: *mut u8, len: usize, code: bool) {
        let p = unsafe { VirtualAlloc(at, len, 0x1000, if code { 0x40 } else { 4 }) };
        assert!(!p.is_null(), "x86 jit: no memory");
    }

    /// Lets the translator look at faults first.
    #[cfg(unix)]
    pub fn catch() {
        for (n, sig) in [libc::SIGSEGV, libc::SIGBUS, libc::SIGFPE]
            .into_iter()
            .enumerate()
        {
            unsafe {
                let mut a: libc::sigaction = std::mem::zeroed();
                a.sa_sigaction = handler as *const () as usize;
                a.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                libc::sigaction(sig, &a, (&raw mut BEFORE[n]).cast());
            }
        }
    }
    #[cfg(unix)]
    static mut BEFORE: [std::mem::MaybeUninit<libc::sigaction>; 3] =
        [const { std::mem::MaybeUninit::zeroed() }; 3];
    #[cfg(unix)]
    unsafe extern "C" fn handler(sig: i32, info: *mut libc::siginfo_t, c: *mut libc::c_void) {
        unsafe {
            let regs = &mut (*c.cast::<libc::ucontext_t>()).uc_mcontext.gregs;
            if let Some(ip) = super::fault(regs[16] as u64) {
                regs[16] = ip as i64;
                return;
            }
            let n = match sig {
                libc::SIGSEGV => 0,
                libc::SIGBUS => 1,
                _ => 2,
            };
            let before = &*(&raw const BEFORE[n]).cast::<libc::sigaction>();
            match before.sa_sigaction {
                libc::SIG_DFL | libc::SIG_IGN => {
                    libc::sigaction(sig, before, std::ptr::null_mut());
                }
                f if before.sa_flags & libc::SA_SIGINFO != 0 => {
                    let f: unsafe extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) =
                        std::mem::transmute(f);
                    f(sig, info, c)
                }
                f => {
                    let f: unsafe extern "C" fn(i32) = std::mem::transmute(f);
                    f(sig)
                }
            }
        }
    }

    #[cfg(windows)]
    #[repr(C)]
    struct Pointers {
        record: *mut u32,
        context: *mut u8,
    }
    #[cfg(windows)]
    pub fn catch() {
        unsafe { AddVectoredExceptionHandler(1, handler) };
    }
    #[cfg(windows)]
    unsafe extern "system" fn handler(p: *mut Pointers) -> i32 {
        // Rip of CONTEXT
        unsafe {
            let ip = (*p).context.add(0xf8).cast::<u64>();
            match super::fault(*ip) {
                Some(to) => {
                    *ip = to;
                    -1
                }
                None => {
                    if super::ours(*ip) {
                        let code = *(*p).record;
                        let rsp = *(*p).context.add(0x98).cast::<u64>();
                        eprintln!(
                            "x86 jit: exception {code:#x} at {ip:#x}, rsp {rsp:#x}",
                            ip = *ip
                        );
                    }
                    0
                }
            }
        }
    }
}

/// Where each CPU's code is, and what in it the processor may refuse
static FAULTS: [(AtomicU64, AtomicPtr<Cpu>); CPUS] =
    [const { (AtomicU64::new(0), AtomicPtr::new(std::ptr::null_mut())) }; CPUS];

/// The processor refused an instruction at this address, as those that want their operand
/// aligned. If it is one of the guest's: where to go on, so that the emulator takes it.
fn fault(ip: u64) -> Option<u64> {
    for (arena, cpu) in &FAULTS {
        let at = arena.load(Ordering::Acquire);
        if at != 0 && (at..at + HOT as u64).contains(&ip) {
            // SAFETY: this thread runs the code of that CPU, so nothing changes it now.
            unsafe {
                let c = &*cpu.load(Ordering::Acquire);
                let off = (ip - at) as u32;
                let k = c.risky.binary_search_by_key(&off, |r| r.0).ok()?;
                (*c.st).site = c.risky[k].1;
            }
            return Some(pocketbox_x86_exit as *const () as u64);
        }
    }
    None
}

/// Whether this is an address in translated code
#[cfg(windows)]
fn ours(ip: u64) -> bool {
    FAULTS.iter().any(|(arena, _)| {
        let at = arena.load(Ordering::Acquire);
        at != 0 && (at..at + ARENA as u64).contains(&ip)
    })
}

/// What was translated of a page of code at one address
struct CodePage {
    /// The page when that was, and the start of the one behind it
    bytes: Vec<u8>,
    /// Ranges that count, from their start
    used: Vec<(u16, u16)>,
    entries: HashMap<u16, (usize, usize)>,
    bodies: HashMap<u16, usize>,
    /// Another page an instruction goes on in
    second: bool,
}

const MARK_CODE: u8 = 1;
/// Which pages of the VM's memory have code some CPU has translated and trusts
static CODE: OnceLock<Vec<AtomicU8>> = OnceLock::new();
/// Goes up when a page of code may have been written
static WRITTEN: AtomicU64 = AtomicU64::new(0);
/// Goes up when a page became one of code
static MARKED: AtomicU64 = AtomicU64::new(0);

struct Cpu {
    /// The state, in a region of its own with room below for signal handlers
    id: usize,
    st: *mut State,
    arena: *mut u8,
    used: usize,
    cold_used: usize,
    /// How far the two parts of the arena can be used
    ready: [usize; 2],
    /// Instructions that may fault, by their place, and their sites
    risky: Vec<(u32, u32)>,
    sites: Vec<Site>,
    pages: HashMap<(u64, u64), CodePage>,
    /// Virtual pages whose code was looked at since the last flush, and where they are
    checked: HashMap<u64, u64>,
    tlb_used: Vec<u16>,
    tlb2_used: Vec<u16>,
    jumps_used: Vec<u16>,
    jumps2_used: Vec<u16>,
    miss: usize,
    again: usize,
    slow: [usize; 48],
    pgd: u64,
    written: u64,
    marked: u64,
}
unsafe impl Send for Cpu {}

static CPU: [Mutex<Option<Box<Cpu>>>; CPUS] = [const { Mutex::new(None) }; CPUS];
struct Slot {
    stop: AtomicPtr<u32>,
    irq: AtomicPtr<u32>,
    end: AtomicU64,
    asked: AtomicBool,
    /// The MARKED its TLB follows; the highest while no guest code runs
    seen: AtomicU64,
}
static SLOTS: [Slot; CPUS] = [const {
    Slot {
        stop: AtomicPtr::new(std::ptr::null_mut()),
        irq: AtomicPtr::new(std::ptr::null_mut()),
        end: AtomicU64::new(u64::MAX),
        asked: AtomicBool::new(false),
        seen: AtomicU64::new(u64::MAX),
    }
}; CPUS];
impl Slot {
    fn stop(&self) {
        let at = self.stop.load(Ordering::SeqCst);
        if !at.is_null() {
            // SAFETY: states are never freed.
            unsafe { AtomicU32::from_ptr(at) }.store(1, Ordering::SeqCst);
        }
    }
}

fn now() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// An interrupt may have been made pending.
pub fn kick() {
    fence(Ordering::SeqCst);
    for s in &SLOTS {
        let irq = s.irq.load(Ordering::SeqCst);
        // SAFETY: the word is in the VM's memory, which stays.
        if !irq.is_null() && unsafe { irq.read_volatile() } != 0 {
            s.stop();
        }
    }
}
pub fn stop_all() {
    for s in &SLOTS {
        s.asked.store(true, Ordering::SeqCst);
        s.stop();
    }
}

static STATS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
static LEFT: Mutex<Option<HashMap<u64, u64>>> = Mutex::new(None);
fn count(i: usize) {
    STATS[i].fetch_add(1, Ordering::Relaxed);
}
#[cfg_attr(windows, allow(dead_code))]
extern "C" fn told() {
    let s = STATS.each_ref().map(|v| v.load(Ordering::Relaxed));
    eprintln!(
        "x86 jit: {} system calls, {} filled, {} faults, {} stopped, {} emulated, {} strings, {} links, {} dispatched, {} blocks, {} pages dropped, {} pages checked, {} full flushes",
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11]
    );
    if let Some(left) = LEFT.lock().unwrap().take() {
        let mut v: Vec<_> = left.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        for (code, n) in v.into_iter().take(24) {
            eprintln!("  {n} {:02x?}", code.to_be_bytes());
        }
    }
}
/// POCKETBOX_PROF=SECONDS: samples until then, and tells where the time went.
#[cfg(unix)]
static SAMPLES: [AtomicU64; 1 << 16] = [const { AtomicU64::new(0) }; 1 << 16];
#[cfg(unix)]
static SAMPLED: AtomicU64 = AtomicU64::new(0);
static BLOCKS: Mutex<Vec<(u64, u64, u64)>> = Mutex::new(Vec::new());
#[cfg(unix)]
extern "C" fn sample(_: i32, _: *mut libc::siginfo_t, c: *mut libc::c_void) {
    let ip = unsafe { (*c.cast::<libc::ucontext_t>()).uc_mcontext.gregs[16] } as u64;
    let n = SAMPLED.fetch_add(1, Ordering::Relaxed);
    SAMPLES[n as usize & 0xffff].store(ip, Ordering::Relaxed);
}
#[cfg(unix)]
fn prof() {
    let Some(secs) = std::env::var("POCKETBOX_PROF")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    unsafe {
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = sample as *const () as usize;
        a.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        libc::sigaction(libc::SIGPROF, &a, std::ptr::null_mut());
        std::thread::sleep(std::time::Duration::from_secs(secs));
        SAMPLED.store(0, Ordering::Relaxed);
        SAMPLES.iter().for_each(|s| s.store(0, Ordering::Relaxed));
        let t = libc::itimerval {
            it_interval: libc::timeval {
                tv_sec: 0,
                tv_usec: 1000,
            },
            it_value: libc::timeval {
                tv_sec: 0,
                tv_usec: 1000,
            },
        };
        libc::setitimer(libc::ITIMER_PROF, &t, std::ptr::null_mut());
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    let blocks = BLOCKS.lock().unwrap();
    let mut by = HashMap::<(u64, u64, u64), Vec<u64>>::new();
    let mut out = HashMap::<u64, u64>::new();
    let mut n = 0;
    for s in SAMPLES
        .iter()
        .map(|s| s.load(Ordering::Relaxed))
        .filter(|s| *s != 0)
    {
        n += 1;
        match blocks.iter().rev().find(|b| b.0 <= s && s < b.0 + b.1) {
            Some(b) => by.entry(*b).or_default().push(s - b.0),
            None => *out.entry(s >> 8 << 8).or_default() += 1,
        }
    }
    let own = pocketbox_x86_exit as *const () as u64;
    eprintln!(
        "prof: {n} samples, {} in blocks",
        by.values().map(Vec::len).sum::<usize>()
    );
    let mut v: Vec<_> = by.into_iter().collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.1.len()));
    for ((at, len, pc), mut o) in v.into_iter().take(14) {
        o.sort();
        let mut hot = HashMap::<u64, u64>::new();
        o.iter().for_each(|o| *hot.entry(*o).or_default() += 1);
        let mut hot: Vec<_> = hot.into_iter().collect();
        hot.sort_by_key(|h| std::cmp::Reverse(h.1));
        hot.truncate(5);
        eprint!("prof {} pc {pc:x} hot {hot:x?} code ", o.len());
        for k in 0..len.min(400) {
            eprint!("{:02x}", unsafe { *((at + k) as *const u8) });
        }
        eprintln!();
    }
    let mut v: Vec<_> = out.into_iter().collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    for (at, n) in v.into_iter().take(12) {
        eprintln!("prof out {n} exit{:+x}", at as i64 - own as i64);
    }
    told();
    std::process::exit(9);
}
fn stats() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("POCKETBOX_STATS").is_some();
        if on {
            *LEFT.lock().unwrap() = Some(HashMap::new());
            #[cfg(unix)]
            unsafe {
                libc::atexit(told);
            }
        }
        on
    })
}

/// The kernel wrote to memory that may be code.
pub fn wrote(at: u64, len: u64) {
    let Some(code) = CODE.get() else { return };
    for p in at >> 12..=(at + len.max(1) - 1) >> 12 {
        if let Some(c) = code.get(p as usize)
            && c.load(Ordering::Relaxed) != 0
            && c.swap(0, Ordering::SeqCst) != 0
        {
            WRITTEN.fetch_add(1, Ordering::SeqCst);
            stop_running();
        }
    }
}
fn stop_running() {
    for s in &SLOTS {
        s.stop();
    }
}

impl Cpu {
    fn new(id: usize) -> Self {
        // SAFETY: plain mappings, kept for good.
        unsafe {
            let len = (GUARD + size_of::<State>()).next_multiple_of(1 << 16);
            let st = sys::reserve(0, len, false);
            assert!(!st.is_null(), "x86 jit: no memory");
            sys::commit(st, len, false);
            let st = st.add(GUARD).cast::<State>();
            // Near our own code, which it jumps to
            let own = pocketbox_x86_exit as *const () as usize;
            let mut arena = std::ptr::null_mut::<u8>();
            for k in 1..64usize {
                for hint in [
                    (own & !0x1fffff).wrapping_sub(k * (24 << 20) + ARENA),
                    (own & !0x1fffff) + k * (24 << 20),
                ] {
                    if arena.is_null() {
                        arena = sys::reserve(hint, ARENA, true);
                    }
                }
            }
            assert!(!arena.is_null(), "x86 jit: no memory for code");
            let mut cpu = Self {
                id,
                st,
                arena,
                used: 0,
                cold_used: 0,
                ready: [0; 2],
                risky: Vec::new(),
                sites: Vec::new(),
                pages: HashMap::new(),
                checked: HashMap::new(),
                tlb_used: Vec::new(),
                tlb2_used: Vec::new(),
                jumps_used: Vec::new(),
                jumps2_used: Vec::new(),
                miss: 0,
                again: 0,
                slow: [0; 48],
                pgd: 0,
                written: 0,
                marked: 0,
            };
            for i in 0..TLB {
                (*st).tlb[i] = nothing(i);
                (*st).tlb2[i] = nothing(i);
            }
            (*st).stack = Entry {
                read: 1 << 63,
                write: 1 << 63,
                add: 0,
                pad: 0,
            };
            cpu.reset();
            cpu
        }
    }

    /// Forgets all code.
    fn reset(&mut self) {
        self.used = 0;
        self.cold_used = 0;
        self.sites.clear();
        self.risky.clear();
        self.pages.clear();
        self.checked.clear();
        let known = HashMap::new();
        let mut a = Asm {
            c: Vec::new(),
            base: self.arena as usize,
            hot: Vec::new(),
            hot_base: 0,
            cold_base: 0,
            bias: 0,
            pc: 0,
            risky: Vec::new(),
            arena: self.arena as usize,
            slow: &[0; 48],
            again: 0,
            sites: &mut self.sites,
            cold: Vec::new(),
            page: &[],
            vpage: 0,
            known: &known,
            starts: HashMap::new(),
        };
        a.store(R10, M::S(st!(target)));
        let site = a.site(Way::Dispatch, 0, 0);
        a.leave(site);
        // The block was another one: r10 has the address, the flags are saved if of use.
        let again = a.base + a.c.len();
        a.op(true, &[0x8b], R11, M::R(R10));
        a.op(true, &[0xc1], 5, M::R(R11));
        a.c.push(14);
        a.op(false, &[0x33], R11, M::R(R10));
        a.b(&[0x45, 0x0f, 0xb7, 0xdb]); // movzx r11d, r11w
        a.op(false, &[0xc1], 4, M::R(R11));
        a.c.push(4);
        a.op(true, &[0x3b], R10, M::X(R11, 0, st!(jumps2)));
        a.b(&[0x0f, 0x85]);
        let no = a.c.len();
        a.i32(0);
        a.alui(false, 7, M::S(st!(stop)), 0);
        a.b(&[0x0f, 0x85]);
        let stop = a.c.len();
        a.i32(0);
        a.restore_flags();
        a.op(false, &[0xff], 4, M::X(R11, 0, st!(jumps2) + 8));
        a.to_here(no);
        a.to_here(stop);
        a.restore_flags();
        a.store(R10, M::S(st!(target)));
        a.leave(site);
        let mut at = [0; 48];
        for (n, at) in at.iter_mut().enumerate() {
            *at = a.base + a.c.len();
            a.slow_way(n & 4 != 0, n & 2 != 0, 1 << (n >> 3), n & 1 != 0);
        }
        let c = a.c;
        self.slow = at;
        self.again = again;
        self.miss = self.put(&c);
        self.jumps_used.clear();
        // SAFETY: the state is this CPU's.
        unsafe {
            (*self.st).jumps.fill(self.miss as u64);
            (*self.st).jumps2.fill([1 << 63 | 1, 0]);
        };
    }
    /// Sees to it that both parts have so much more room.
    fn room(&mut self, more: usize) {
        for (k, (start, used)) in [(0, self.used), (HOT, self.cold_used)]
            .into_iter()
            .enumerate()
        {
            while self.ready[k] < used + more {
                // SAFETY: inside the arena: the callers see to it.
                unsafe { sys::commit(self.arena.add(start + self.ready[k]), 1 << 20, true) };
                self.ready[k] += 1 << 20;
            }
        }
    }
    fn put(&mut self, code: &[u8]) -> usize {
        self.room(code.len());
        // SAFETY: the callers see to the room.
        unsafe {
            let at = self.arena.add(self.used);
            std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len());
            self.used += code.len().next_multiple_of(16);
            at as usize
        }
    }

    fn forget_jumps(&mut self) {
        for j in self.jumps_used.drain(..) {
            unsafe { (*self.st).jumps[j as usize] = self.miss as u64 };
        }
        for j in self.jumps2_used.drain(..) {
            unsafe { (*self.st).jumps2[j as usize] = [1 << 63 | 1, 0] };
        }
    }
    fn forget_stack(&mut self) {
        let s = unsafe { &mut (*self.st).stack };
        (s.read, s.write) = (1 << 63, 1 << 63);
    }
    fn flush_all(&mut self) {
        count(11);
        for i in self.tlb_used.drain(..) {
            unsafe { (*self.st).tlb[i as usize] = nothing(i as usize) };
        }
        for i in self.tlb2_used.drain(..) {
            unsafe { (*self.st).tlb2[i as usize] = nothing(i as usize) };
        }
        self.forget_stack();
        self.checked.clear();
        self.forget_jumps();
    }
    fn flush_page(&mut self, va: u64) {
        let i = (va >> 12) as usize & (TLB - 1);
        let e = unsafe { &mut (*self.st).tlb[i] };
        let page = va & !0xfff;
        if e.read == page || e.write == page {
            *e = nothing(i);
        }
        let i = second(va);
        let e = unsafe { &mut (*self.st).tlb2[i] };
        if e.read == page || e.write == page {
            *e = nothing(i);
        }
        let s = unsafe { &(*self.st).stack };
        if s.read == page || s.write == page {
            self.forget_stack();
        }
        // Also the one whose last instruction goes on in this one
        let a = self.checked.remove(&page).is_some();
        let b = self.checked.remove(&page.wrapping_sub(4096)).is_some();
        if a || b {
            self.forget_jumps();
        }
    }

    /// Others may have written code or made pages code since the last time.
    fn news(&mut self) {
        let written = WRITTEN.load(Ordering::SeqCst);
        if written != self.written {
            self.written = written;
            self.checked.clear();
            self.forget_jumps();
        }
        self.follow();
    }
    /// No store of this CPU goes to a page of code unnoticed from here on.
    fn follow(&mut self) {
        loop {
            let marked = MARKED.load(Ordering::SeqCst);
            if marked != self.marked {
                self.marked = marked;
                self.protect(None);
            }
            SLOTS[self.id].seen.store(marked, Ordering::SeqCst);
            if MARKED.load(Ordering::SeqCst) == marked {
                return;
            }
        }
    }
    /// Stores to that page, or to any one, have to ask again.
    fn protect(&mut self, page: Option<u64>) {
        let st = unsafe { &mut *self.st };
        for &i in &self.tlb_used {
            let e = &mut st.tlb[i as usize];
            if page.is_none_or(|p| e.add == p) {
                e.write = nothing(i as usize).write;
            }
        }
        for &i in &self.tlb2_used {
            let e = &mut st.tlb2[i as usize];
            if page.is_none_or(|p| e.add == p) {
                e.write = nothing(i as usize).write;
            }
        }
        if page.is_none_or(|p| st.stack.add == p) {
            st.stack.write = 1 << 63;
        }
    }

    /// The code for pc, (from other pages, from its own), translated if need be.
    fn code(&mut self, mem: &Mem, pc: u64) -> Option<(usize, usize)> {
        if self.used + (1 << 20) > HOT || self.cold_used + (1 << 20) > ARENA - HOT {
            self.reset();
        }
        let vpage = pc & !0xfff;
        let phys = match self.checked.get(&vpage) {
            Some(&p) => p,
            None => {
                let p = mem.walk(vpage, PTE_X)?;
                count(10);
                let next = mem.walk(vpage + 4096, PTE_X);
                self.trust(p);
                if self.pages.get(&(p, vpage)).is_some_and(|o| o.second)
                    && let Some(n) = next
                {
                    self.trust(n);
                }
                if let Some(old) = self.pages.get(&(p, vpage)) {
                    let now = whole(mem, p, next, old.second);
                    let same = old.used.iter().all(|&(a, b)| {
                        now.get(a as usize..b as usize) == old.bytes.get(a as usize..b as usize)
                    });
                    if !same {
                        count(9);
                        self.pages.remove(&(p, vpage));
                    }
                }
                self.checked.insert(vpage, p);
                p
            }
        };
        let off = (pc & 0xfff) as u16;
        if let Some(page) = self.pages.get(&(phys, vpage))
            && let Some(&at) = page.entries.get(&off)
        {
            return Some(at);
        }
        count(8);
        self.room(1 << 20);
        let next = mem.walk(vpage + 4096, PTE_X);
        let bytes = whole(mem, phys, next, true);
        // Written since it was checked: nothing of before counts.
        if self.pages.get(&(phys, vpage)).is_some_and(|old| {
            old.used.iter().any(|&(a, b)| {
                bytes.get(a as usize..b as usize) != old.bytes.get(a as usize..b as usize)
            })
        }) {
            self.pages.remove(&(phys, vpage));
        }
        let page = self.pages.entry((phys, vpage)).or_insert_with(|| CodePage {
            bytes: bytes.clone(),
            used: Vec::new(),
            entries: HashMap::new(),
            bodies: HashMap::new(),
            second: false,
        });
        let mut a = Asm {
            c: Vec::with_capacity(4096),
            base: self.arena as usize + self.used,
            hot: Vec::new(),
            hot_base: self.arena as usize + self.used,
            cold_base: self.arena as usize + HOT + self.cold_used,
            bias: 0,
            pc: 0,
            risky: Vec::new(),
            arena: self.arena as usize,
            slow: &self.slow,
            again: self.again,
            sites: &mut self.sites,
            cold: Vec::new(),
            page: &bytes,
            vpage,
            known: &page.bodies,
            starts: HashMap::new(),
        };
        let (entry, body) = a.block(pc);
        let base = a.hot_base;
        let cold = a.c;
        let c = a.hot;
        let risky = a.risky;
        self.risky.extend(risky);
        // SAFETY: the check above sees to the room.
        unsafe {
            let at = self.arena.add(HOT + self.cold_used);
            std::ptr::copy_nonoverlapping(cold.as_ptr(), at, cold.len());
            self.cold_used += cold.len();
        }
        // Everything it looked at: more than its instructions does no harm.
        let end = (off as usize + 64 * 15).min(bytes.len());
        let end = reach(&bytes, off as usize, end);
        let tail = bytes[4096.min(bytes.len())..].to_vec();
        page.bytes = bytes;
        page.used.push((off, end as u16));
        let second = end > 4096 && !page.second;
        page.second |= end > 4096;
        BLOCKS
            .lock()
            .unwrap()
            .push((base as u64, c.len() as u64, pc));
        page.entries.insert(off, (base + entry, base + body));
        page.bodies.insert(off, base + body);
        self.put(&c);
        if second && let Some(n) = next {
            self.trust(n);
            if whole(mem, phys, next, true)[4096..] != tail[..] {
                self.pages.remove(&(phys, vpage));
                return self.code(mem, pc);
            }
        }
        Some((base + entry, base + body))
    }

    /// From now on a store to this page has to be noticed. Returns when all CPUs do.
    fn trust(&mut self, page: u64) {
        SLOTS[self.id].seen.store(u64::MAX, Ordering::SeqCst);
        let code = CODE.get().unwrap();
        if code[(page >> 12) as usize].swap(MARK_CODE, Ordering::SeqCst) == 0 {
            MARKED.fetch_add(1, Ordering::SeqCst);
        }
        let marked = MARKED.load(Ordering::SeqCst);
        for s in &SLOTS {
            let mut n = 0u32;
            while s.seen.load(Ordering::SeqCst) < marked {
                s.stop();
                n += 1;
                if n > 100 {
                    std::thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
        }
        self.follow();
    }

    /// Puts the page of va into the TLB. None: not possible for the kernel or the emulator.
    fn fill(&mut self, mem: &Mem, va: u64, write: bool) -> Option<Filled> {
        let page = va & !0xfff;
        if va >> 47 != 0 {
            return Some(Filled::No);
        }
        let Some((pte, phys)) = mem.leaf(va) else {
            return Some(Filled::No);
        };
        if pte & if write { PTE_W } else { PTE_R } != if write { PTE_W } else { PTE_R } {
            return Some(Filled::No);
        }
        let code = &CODE.get().unwrap()[(phys >> 12) as usize];
        let mut is_code = code.load(Ordering::SeqCst) != 0;
        let mut was = false;
        if write && is_code {
            code.store(0, Ordering::SeqCst);
            self.written = WRITTEN.fetch_add(1, Ordering::SeqCst) + 1;
            self.checked.clear();
            self.forget_jumps();
            stop_running();
            is_code = false;
            was = true;
        }
        let i = (va >> 12) as usize & (TLB - 1);
        let st = unsafe { &mut *self.st };
        let none = nothing(i);
        let can = |need: u64| pte & need == need;
        let e = Entry {
            read: if can(PTE_R) { page } else { none.read },
            write: if can(PTE_W) && !is_code {
                page
            } else {
                none.write
            },
            add: mem.base as u64 + phys,
            pad: 0,
        };
        if st.tlb[i].read == none.read && st.tlb[i].write == none.write {
            self.tlb_used.push(i as u16);
        }
        st.tlb[i] = e;
        // The places without a page have tags of their own.
        let i = second(va);
        let none = nothing(i);
        if st.tlb2[i].read == none.read && st.tlb2[i].write == none.write {
            self.tlb2_used.push(i as u16);
        }
        st.tlb2[i] = Entry {
            read: if e.read == page { page } else { none.read },
            write: if e.write == page { page } else { none.write },
            ..e
        };
        Some(if was { Filled::Code } else { Filled::Yes })
    }
}
#[derive(PartialEq)]
enum Filled {
    Yes,
    /// It had code: what comes next may have changed.
    Code,
    No,
}

fn slow(stack: bool, write: bool, size: u32, saved: bool) -> usize {
    (size.trailing_zeros() as usize) << 3
        | (stack as usize) << 2
        | (write as usize) << 1
        | saved as usize
}
fn second(va: u64) -> usize {
    (va >> 12 ^ va >> 25) as usize & (TLB - 1)
}
fn nothing(i: usize) -> Entry {
    let tag = (!(i as u64) & (TLB as u64 - 1)) << 12 | 1 << 63;
    Entry {
        read: tag,
        write: tag,
        add: 0,
        pad: 0,
    }
}

fn whole(mem: &Mem, page: u64, next: Option<u64>, second: bool) -> Vec<u8> {
    let mut v = vec![
        0u8;
        if second && next.is_some() {
            4096 + 15
        } else {
            4096
        }
    ];
    // SAFETY: `at` checks both ranges.
    unsafe {
        std::ptr::copy_nonoverlapping(mem.at(page, 4096), v.as_mut_ptr(), 4096);
        if let Some(n) = next
            && v.len() > 4096
        {
            std::ptr::copy_nonoverlapping(mem.at(n, 15), v.as_mut_ptr().add(4096), 15);
        }
    }
    v
}

/// The end of what a block that starts at `at` can depend on, less than `max`.
fn reach(bytes: &[u8], mut at: usize, max: usize) -> usize {
    let mut n = 0;
    let mut end = at;
    // The block, and the look ahead behind it
    while at < 4096 && n < 80 {
        let Some(i) = decode(&bytes[at..]) else {
            return (at + 15).min(bytes.len());
        };
        at += i.len as usize;
        end = at;
        n += 1;
        if matches!(
            what(&i, true).kind,
            Kind::Ret | Kind::Jump | Kind::JumpInd | Kind::Call | Kind::CallInd
        ) {
            break;
        }
    }
    end.min(max.max(end))
}

pub fn flush(cpu: usize, start: u64, end: u64) {
    let mut c = CPU[cpu].lock().unwrap();
    let Some(c) = c.as_mut() else { return };
    let (first, last) = (start >> 12, end.wrapping_sub(1) >> 12);
    if end == u64::MAX || last.wrapping_sub(first) >= 256 {
        c.flush_all();
    } else if end > start {
        for vpn in first..=last {
            c.flush_page(vpn << 12);
        }
    }
}

const REGS_LEN: usize = 992;

/// POCKETBOX_X86=emulator leaves everything to the emulator in the kernel, to compare.
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("POCKETBOX_X86").is_none_or(|v| v != "emulator"))
}

/// Runs the task until the kernel is needed; returns the event of `kw_x64_run`, NONE or ONE.
///
/// # Safety
///
/// `base` must point to `len` bytes of guest memory that stays mapped for good.
pub unsafe fn run(base: *mut u8, len: usize, id: usize, cpu: u64, regs: u64) -> i32 {
    if !on() {
        return NONE;
    }
    let mut mem = Mem {
        base,
        len,
        phys_base: 0,
        pgd: 0,
    };
    // SAFETY: `at` checks the range; the kernel does not touch it meanwhile.
    let r = unsafe { &mut *mem.at(regs, REGS_LEN).cast::<[u64; REGS_LEN / 8]>() };
    let half = |at: usize| (r[at / 8] >> (at % 8 * 8)) as u16;
    if half(180) != 0
        || half(168) != 0x33
        || r[17] & 0x100 != 0
        || r[120] != 0
        || (172..180)
            .step_by(2)
            .any(|s| !matches!(half(s), 0..=3 | 0x2b))
    {
        return NONE;
    }
    if r[17] & 0x400 != 0 || (r[35] >> 32) as u32 & 0x1f80 != 0x1f80 {
        // Strings backwards, or floating-point traps
        return ONE;
    }
    mem.phys_base = mem.r64(cpu);
    mem.pgd = mem.r64(cpu + 8);
    let irq: *const u32 = mem.at(mem.r64(cpu + 16), 4).cast();
    let budget = mem.r64(cpu + 24);
    if budget == 0 {
        return BUDGET;
    }
    CODE.get_or_init(|| {
        now();
        sys::catch();
        #[cfg(unix)]
        std::thread::spawn(prof);
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_micros(500));
                let now = now();
                for s in &SLOTS {
                    if s.end.load(Ordering::Relaxed) <= now {
                        s.stop();
                    }
                }
            }
        });
        (0..len >> 12).map(|_| AtomicU8::new(0)).collect()
    });
    let mut guard = CPU[id].lock().unwrap();
    let c = guard.get_or_insert_with(|| {
        let mut c = Box::new(Cpu::new(id));
        FAULTS[id].1.store(&raw mut *c, Ordering::Release);
        FAULTS[id].0.store(c.arena as u64, Ordering::Release);
        c
    });
    if c.pgd != mem.pgd || mem.r32(cpu + 68) != 0 {
        c.pgd = mem.pgd;
        c.flush_all();
    }
    // SAFETY: the state is this CPU's.
    let st = unsafe { &mut *c.st };
    st.gpr.copy_from_slice(&r[..16]);
    (st.r10, st.r11, st.r15) = (r[10], r[11], r[15]);
    (st.fs, st.gs) = (r[19], r[20]);
    st.flags = r[17] & 0xcd5 | 2;
    st.mxcsr = (r[35] >> 32) as u32;
    st.cpu = id as u64;
    // SAFETY: as long as the array.
    unsafe { std::ptr::copy_nonoverlapping(r[56..].as_ptr(), st.ymm.as_mut_ptr().cast(), 64) };
    let mut pc = r[16];
    let slot = &SLOTS[id];
    let start = now();
    let end = start + budget;
    slot.irq.store(irq.cast_mut(), Ordering::SeqCst);
    slot.end.store(end, Ordering::SeqCst);
    slot.stop.store(&raw mut st.stop, Ordering::SeqCst);

    let mut access = 0;
    let mut address = 0;
    let mut resume: Option<usize> = None;
    let event = loop {
        // SAFETY: the word is the state's; others write it too.
        let stop = unsafe { AtomicU32::from_ptr(&raw mut st.stop) };
        if resume.is_none() || stop.load(Ordering::SeqCst) != 0 {
            if resume.is_none() {
                stop.store(0, Ordering::SeqCst);
                if slot.asked.swap(false, Ordering::SeqCst) || unsafe { irq.read_volatile() } != 0 {
                    count(3);
                    break INTERRUPT;
                }
                if now() >= end {
                    count(3);
                    break BUDGET;
                }
                c.news();
            }
        }
        let at = match resume.take() {
            Some(at) => at,
            None => match c.code(&mem, pc) {
                Some((entry, body)) => {
                    let j = pc as u16;
                    if st.jumps[j as usize] != entry as u64 {
                        st.jumps[j as usize] = entry as u64;
                        c.jumps_used.push(j);
                    }
                    let j = (pc >> 14 ^ pc) as u16;
                    st.jumps2[j as usize] = [pc, body as u64];
                    c.jumps2_used.push(j);
                    body
                }
                None => {
                    count(2);
                    (access, address) = (2, pc);
                    break FAULT;
                }
            },
        };
        st.resume = at as u64;
        st.upper = st.ymm.iter().fold(0, |a, y| a | y[2] | y[3]);
        // SAFETY: code made for this state.
        unsafe { pocketbox_x86_enter(c.st) };
        let site = c.sites[st.site as usize];
        pc = site.pc;
        match site.way {
            Way::Miss { write, size } => {
                let va = st.target;
                if (va & 0xfff) + size as u64 > 4096 {
                    break ONE;
                }
                match c.fill(&mem, va, write) {
                    Some(f) if f == Filled::Yes || f == Filled::Code && va >> 12 != pc >> 12 => {
                        count(1);
                        if site_is_stack(va, st) {
                            st.stack = st.tlb[(va >> 12) as usize & (TLB - 1)];
                        }
                        resume = Some(site.at);
                    }
                    Some(Filled::Code) => break ONE,
                    _ => {
                        if va >> 47 != 0 {
                            break ONE;
                        }
                        count(2);
                        (access, address) = (write as u32, va);
                        break FAULT;
                    }
                }
            }
            Way::Link => {
                count(6);
                let before = c.used;
                if let Some((_, body)) = c.code(&mem, pc)
                    && c.used >= before
                {
                    let d = (body as i64 - site.at as i64 - 4) as i32;
                    // SAFETY: the place of a jump's distance in our code.
                    unsafe { (site.at as *mut i32).write_unaligned(d) };
                }
            }
            Way::Go => {}
            Way::Dispatch => {
                count(7);
                pc = st.target;
            }
            Way::One => break ONE,
            Way::Syscall => {
                count(0);
                pc += 2;
                st.gpr[1] = pc;
                st.r11 = st.flags & 0xcd5 | 0x202;
                break SYSCALL;
            }
            Way::Str => match string(c, &mem, st, pc) {
                Str::Done(n) => {
                    count(5);
                    pc += n;
                }
                Str::Fault(write, va) => {
                    count(2);
                    (access, address) = (write as u32, va);
                    break FAULT;
                }
                Str::One => break ONE,
            },
        }
    };
    if event == ONE {
        count(4);
        if stats() {
            let page = mem.walk(pc, PTE_X);
            if let Some(p) = page
                && pc & 0xfff <= 0xff8
                && let Some(left) = LEFT.lock().unwrap().as_mut()
            {
                let word = mem.r64(p + (pc & 0xfff)).swap_bytes();
                *left.entry(word).or_default() += 1;
            }
        }
    }
    slot.seen.store(u64::MAX, Ordering::SeqCst);
    slot.stop.store(std::ptr::null_mut(), Ordering::SeqCst);
    slot.end.store(u64::MAX, Ordering::SeqCst);
    r[..16].copy_from_slice(&st.gpr);
    (r[10], r[11], r[15]) = (st.r10, st.r11, st.r15);
    r[16] = pc;
    r[17] = st.flags & 0xcd5 | r[17] & 0x24_0000 | 0x202;
    r[35] = r[35] & 0xffff_ffff | (st.mxcsr as u64) << 32;
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(st.ymm.as_ptr().cast(), r[56..].as_mut_ptr(), 64) };
    if event < NONE {
        mem.w32(cpu + 40, event as u32);
        mem.w32(cpu + 44, access);
        mem.w64(cpu + 48, address);
        mem.w64(cpu + 56, 0);
    }
    let ran = now() - start;
    let left = if event == BUDGET {
        0
    } else {
        budget.saturating_sub(ran).max(1)
    };
    mem.w64(cpu + 24, left);
    mem.w64(cpu + 32, mem.r64(cpu + 32).wrapping_add(budget - left));
    event
}

fn site_is_stack(va: u64, st: &State) -> bool {
    va & !0xfff == st.gpr[4] & !0xfff || va & !0xfff == st.gpr[4].wrapping_sub(8) & !0xfff
}

enum Str {
    Done(u64),
    Fault(bool, u64),
    One,
}

/// movs and stos, forwards
fn string(c: &mut Cpu, mem: &Mem, st: &mut State, pc: u64) -> Str {
    let Some(p) = mem.walk(pc, PTE_X) else {
        return Str::One;
    };
    let off = pc & 0xfff;
    if off > 0xfe0 {
        return Str::One;
    }
    // SAFETY: inside the page.
    let i = decode(unsafe { std::slice::from_raw_parts(mem.at(p + off, 15), 15) });
    let Some(i) = i else { return Str::One };
    let unit = if i.op & 1 == 0 { 1 } else { i.size() as u64 };
    let copy = i.op < 0xa8;
    let mut left = if i.rep != 0 { st.gpr[1] } else { 1 };
    let result = loop {
        if left == 0 {
            break Str::Done(i.len as u64);
        }
        let to = st.gpr[7];
        let from = st.gpr[6];
        let mut room = 4096 - (to & 0xfff);
        if copy {
            room = room.min(4096 - (from & 0xfff));
        }
        let n = left.min(room / unit);
        if n == 0 || to >> 47 != 0 || copy && from >> 47 != 0 {
            break Str::One;
        }
        let source = if copy {
            match mem.walk(from, PTE_R) {
                Some(p) => p + (from & 0xfff),
                None => break Str::Fault(false, from),
            }
        } else {
            0
        };
        // Through the TLB, which knows about code
        let k = (to >> 12) as usize & (TLB - 1);
        if st.tlb[k].write != to & !0xfff {
            match c.fill(mem, to, true) {
                Some(Filled::Yes | Filled::Code) => {}
                _ => break Str::Fault(true, to),
            }
        }
        let bytes = (n * unit) as usize;
        let target = (st.tlb[k].add + (to & 0xfff)) as *mut u8;
        // SAFETY: both ranges are inside pages of the VM's memory.
        unsafe {
            if copy {
                let source = mem.at(source, bytes);
                let ahead = (target as usize).wrapping_sub(source as usize);
                if ahead >= bytes {
                    std::ptr::copy(source, target, bytes);
                } else {
                    // The copy reads what it wrote.
                    let mut k = 0;
                    while k < bytes {
                        let mut v = [0u8; 8];
                        let u = unit as usize;
                        std::ptr::copy_nonoverlapping(source.add(k), v.as_mut_ptr(), u);
                        std::ptr::copy_nonoverlapping(v.as_ptr(), target.add(k), u);
                        k += u;
                    }
                }
            } else {
                let v = st.gpr[0].to_le_bytes();
                if unit == 1 || v[..unit as usize].iter().all(|b| *b == v[0]) {
                    std::ptr::write_bytes(target, v[0], bytes);
                } else {
                    for k in 0..n as usize {
                        std::ptr::copy_nonoverlapping(
                            v.as_ptr(),
                            target.add(k * unit as usize),
                            unit as usize,
                        );
                    }
                }
            }
        }
        st.gpr[7] = to + n * unit;
        if copy {
            st.gpr[6] = from + n * unit;
        }
        left -= n;
        if i.rep != 0 {
            st.gpr[1] = left;
        }
    };
    result
}

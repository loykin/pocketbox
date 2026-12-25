//! Translates blocks of A64 user code into x86-64 host code.
//!
//! The busiest guest registers live in host registers (`HOME`), the others and all vector
//! registers in the `State` that rbp points into. rax, rcx, rdx and xmm0-3 are scratch.
//!
//! The guest's flags are kept in the form LAHF and SETO give (`flags_in`), with the carry as A64
//! has it. They are written to the `State` lazily: while `Fl` says EFLAGS holds them, a
//! conditional branch or select uses them directly, and they are saved only when other code would
//! change EFLAGS and an instruction that can follow reads them (`live`).
//!
//! Where x86 and A64 disagree on a result (NaNs, conversions out of range, cases of FMIN), the
//! code leaves before it changes anything, and the kernel's emulator runs the instruction.
//! One difference stays: FPSR.UFC is not set for a result that rounding brings up to the smallest
//! normal number.

use super::{Block, Kind, STATE, Site, State};

pub const TAG_SHIFT: u32 = 12;

const F_C: u32 = 1 << 8;
const F_Z: u32 = 1 << 14;
const F_N: u32 = 1 << 15;

/// N, Z, C, V to bits 15, 14, 8, 0: AH after LAHF, AL after SETO.
pub fn flags_in(nzcv: u32) -> u64 {
    ((nzcv >> 31 & 1) << 15 | (nzcv >> 30 & 1) << 14 | (nzcv >> 29 & 1) << 8 | nzcv >> 28 & 1)
        as u64
}
pub fn flags_out(flags: u64) -> u32 {
    let f = flags as u32;
    (f >> 15 & 1) << 31 | (f >> 14 & 1) << 30 | (f >> 8 & 1) << 29 | (f & 1) << 28
}

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBP: u8 = 5;
/// Has `State::counter` while code runs: every block takes from it.
const LEFT: u8 = 12;
const MEM: u8 = 0xff;
/// The host register of each guest register (31: SP), or MEM.
const HOME: [u8; 32] = {
    let mut h = [MEM; 32];
    h[0] = 3;
    h[1] = 6;
    h[2] = 7;
    h[3] = 8;
    h[4] = 9;
    h[5] = 10;
    h[6] = 11;
    h[19] = 13;
    h[20] = 14;
    h[31] = 15;
    h
};
/// rbp points this far into the State, so that all of State::x is a byte's reach away.
const BIAS: i32 = 128;
const MAX_BLOCK: usize = 64;

// Condition codes
const O: u8 = 0;
const B: u8 = 2;
const AE: u8 = 3;
const E: u8 = 4;
const NE: u8 = 5;
const A: u8 = 7;
const S: u8 = 8;
const P: u8 = 10;

// The two-operand ALU operations
const ADD: u8 = 0;
const OR: u8 = 1;
const ADC: u8 = 2;
const SBB: u8 = 3;
const AND: u8 = 4;
const SUB: u8 = 5;
const XOR: u8 = 6;
const CMP: u8 = 7;

// Shifts, numbered as the shift types of A64
const LSL: u32 = 0;
const LSR: u32 = 1;
const ASR: u32 = 2;
const ROR: u32 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Rm {
    R(u8),
    /// [rbp + disp]
    M(i32),
    /// [base + index * scale + disp]
    I(u8, u8, u8, i32),
}
use Rm::{I, M, R};

#[derive(Clone, Copy, PartialEq)]
enum Fl {
    /// The flags are in the State.
    State,
    /// EFLAGS holds them, with CF the A64 carry.
    Carry,
    /// EFLAGS holds them, with CF its inverse, as x86 subtracts.
    Borrow,
}

#[derive(Clone, Copy)]
enum Known {
    Value(u64),
    /// Plus the address of the page.
    InPage(u64),
}

enum Cold {
    Site(usize),
    /// A conditional branch taken: give back the charge of what it skips and go on at the pc.
    Taken {
        target: u64,
        refund: u32,
        fl: Fl,
        saved: bool,
    },
    /// The slot at rdx + 4 * rcx is not of the pc in rax: try the second place.
    Second,
    /// Leave for the pc in rax.
    Lookup,
    /// Leave for this pc.
    LookupAt(u64),
}

struct Asm<'a> {
    c: Vec<u8>,
    sites: Vec<Site>,
    site_base: usize,
    /// Ends of the rel32 fields to point at cold code.
    cold: Vec<(usize, Cold)>,
    /// As all of them here, less the address of the page.
    pc: u64,
    /// That address, if the code only has to run there.
    only: Option<u64>,
    n: u32,
    k: u32,
    page: &'a [u32; 1024],
    fl: Fl,
    saved: bool,
    /// Guest registers whose value is known.
    known: [Option<Known>; 32],
}

fn bits(w: u32, hi: u32, lo: u32) -> u32 {
    (w >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

fn sext(v: u32, n: u32) -> i64 {
    (((v as u64) << (64 - n)) as i64) >> (64 - n)
}

fn vreg(g: u32) -> i32 {
    STATE.v as i32 - BIAS + 16 * g as i32
}
fn field(off: usize) -> Rm {
    M(off as i32 - BIAS)
}

/// The value of a logical immediate.
fn bitmask(n: u32, immr: u32, imms: u32, sf: bool) -> Option<u64> {
    let len = 31 - (n << 6 | (!imms & 63)).leading_zeros().min(31);
    if len == 0 || (n == 1 && !sf) {
        return None;
    }
    let size = 1 << len;
    let (s, r) = (imms & (size - 1), immr & (size - 1));
    if s == size - 1 {
        return None;
    }
    let ones = (1u64 << (s + 1)) - 1;
    let mask = if size == 64 { !0 } else { (1u64 << size) - 1 };
    let mut e = if r == 0 {
        ones
    } else {
        (ones >> r | ones << (size - r)) & mask
    };
    let mut width = size;
    while width < 64 {
        e |= e << width;
        width *= 2;
    }
    Some(if sf { e } else { e as u32 as u64 })
}

impl Asm<'_> {
    // --- encoding ---

    fn imm32(&mut self, v: i32) {
        self.c.extend(v.to_le_bytes());
    }

    fn modrm(&mut self, reg: u8, rm: Rm) {
        let reg = (reg & 7) << 3;
        let disp = |disp: i32, base: u8| {
            if disp == 0 && base & 7 != RBP {
                0
            } else if i8::try_from(disp).is_ok() {
                0x40
            } else {
                0x80
            }
        };
        let (md, d) = match rm {
            R(r) => {
                self.c.push(0xc0 | reg | r & 7);
                return;
            }
            M(d) => {
                let md = disp(d, RBP);
                self.c.push(md | reg | RBP);
                (md, d)
            }
            I(base, index, scale, d) => {
                let md = disp(d, base);
                self.c.push(md | reg | 4);
                self.c
                    .push((scale.trailing_zeros() as u8) << 6 | (index & 7) << 3 | base & 7);
                (md, d)
            }
        };
        match md {
            0 => {}
            0x40 => self.c.push(d as u8),
            _ => self.imm32(d),
        }
    }

    fn rxb(reg: u8, rm: Rm) -> u8 {
        let (x, b) = match rm {
            R(r) => (0, r >> 3),
            M(_) => (0, 0),
            I(b, x, ..) => (x >> 3, b >> 3),
        };
        (reg >> 3) << 2 | x << 1 | b
    }

    /// prefix, REX, the opcode map's escape (0: none, 1: 0F, 2: 0F 38), opcode and ModRM.
    /// `byte`: reg and rm are byte registers.
    #[allow(clippy::too_many_arguments)] // the fields of an instruction
    fn op(&mut self, prefix: u8, w: bool, map: u8, opc: u8, reg: u8, rm: Rm, byte: bool) {
        if prefix != 0 {
            self.c.push(prefix);
        }
        let rex = (w as u8) << 3 | Self::rxb(reg, rm);
        let low = |r: u8| (4..8).contains(&r);
        if rex != 0 || (byte && (low(reg) || matches!(rm, R(r) if low(r)))) {
            self.c.push(0x40 | rex);
        }
        match map {
            0 => {}
            1 => self.c.push(0x0f),
            _ => self.c.extend([0x0f, 0x38]),
        }
        self.c.push(opc);
        self.modrm(reg, rm);
    }

    /// pp: 0 none, 1 66, 2 F3, 3 F2. map: 1 0F, 2 0F38, 3 0F3A.
    #[allow(clippy::too_many_arguments)]
    fn vex(&mut self, pp: u8, map: u8, w: bool, opc: u8, reg: u8, vvvv: u8, rm: Rm) {
        self.c.extend([
            0xc4,
            (!Self::rxb(reg, rm) & 7) << 5 | map,
            (w as u8) << 7 | (!vvvv & 15) << 3 | pp,
            opc,
        ]);
        self.modrm(reg, rm);
    }

    fn alu(&mut self, w: bool, op: u8, reg: u8, rm: Rm) {
        self.op(0, w, 0, op * 8 + 3, reg, rm, false);
    }
    fn alui(&mut self, w: bool, op: u8, rm: Rm, imm: i32) {
        if let Ok(b) = i8::try_from(imm) {
            self.op(0, w, 0, 0x83, op, rm, false);
            self.c.push(b as u8);
        } else {
            self.op(0, w, 0, 0x81, op, rm, false);
            self.imm32(imm);
        }
    }
    fn mov(&mut self, w: bool, reg: u8, rm: Rm) {
        self.op(0, w, 0, 0x8b, reg, rm, false);
    }
    fn mov_to(&mut self, w: bool, rm: Rm, reg: u8) {
        self.op(0, w, 0, 0x89, reg, rm, false);
    }
    fn lea(&mut self, w: bool, reg: u8, rm: Rm) {
        self.op(0, w, 0, 0x8d, reg, rm, false);
    }
    /// [reg + disp]
    fn at(reg: u8, disp: i32) -> Rm {
        // An index of 4 means none.
        I(reg, 4, 1, disp)
    }
    fn shift(&mut self, w: bool, kind: u32, rm: Rm, by: u32) {
        if by != 0 {
            let ext = [4, 5, 7, 1][kind as usize];
            self.op(0, w, 0, 0xc1, ext, rm, false);
            self.c.push(by as u8);
        }
    }
    /// Never changes EFLAGS.
    fn mov_const(&mut self, reg: u8, v: u64) {
        if v >> 32 == 0 {
            if reg >= 8 {
                self.c.push(0x41);
            }
            self.c.push(0xb8 | reg & 7);
            self.imm32(v as i32);
        } else if v as i32 as i64 as u64 == v {
            self.op(0, true, 0, 0xc7, 0, R(reg), false);
            self.imm32(v as i32);
        } else {
            self.c.extend([0x48 | reg >> 3, 0xb8 | reg & 7]);
            self.c.extend(v.to_le_bytes());
        }
    }
    fn mov_mem_imm(&mut self, rm: Rm, imm: i32) {
        self.op(0, true, 0, 0xc7, 0, rm, false);
        self.imm32(imm);
    }
    fn cmov(&mut self, w: bool, cc: u8, reg: u8, rm: Rm) {
        self.op(0, w, 1, 0x40 | cc, reg, rm, false);
    }
    /// Loads size bytes, zero- or sign-extended (to 32 bits unless w).
    fn read(&mut self, size: u32, signed: bool, w: bool, reg: u8, rm: Rm) {
        match (size, signed) {
            (1, false) => self.op(0, false, 1, 0xb6, reg, rm, matches!(rm, R(_))),
            (2, false) => self.op(0, false, 1, 0xb7, reg, rm, false),
            (1, true) => self.op(0, w, 1, 0xbe, reg, rm, matches!(rm, R(_))),
            (2, true) => self.op(0, w, 1, 0xbf, reg, rm, false),
            (4, true) if w => self.op(0, true, 0, 0x63, reg, rm, false),
            _ => self.mov(size == 8, reg, rm),
        }
    }
    fn write(&mut self, size: u32, rm: Rm, reg: u8) {
        match size {
            1 => self.op(0, false, 0, 0x88, reg, rm, true),
            2 => self.op(0x66, false, 0, 0x89, reg, rm, false),
            _ => self.mov_to(size == 8, rm, reg),
        }
    }

    /// A jump over a few instructions, to be ended by `land`.
    fn skip(&mut self, cc: u8) -> usize {
        self.c.extend([0x70 | cc, 0]);
        self.c.len()
    }
    fn skip_always(&mut self) -> usize {
        self.c.extend([0xeb, 0]);
        self.c.len()
    }
    fn land(&mut self, from: usize) {
        self.c[from - 1] = i8::try_from(self.c.len() - from).unwrap() as u8;
    }

    // --- guest registers ---

    /// Where guest register g is; 31 is SP.
    fn g(g: u32) -> Rm {
        match HOME[g as usize] {
            MEM => M(8 * g as i32 - BIAS),
            r => R(r),
        }
    }
    /// reg = g, with 31 the zero register.
    fn get(&mut self, w: bool, reg: u8, g: u32) {
        if g == 31 {
            self.mov_const(reg, 0);
        } else {
            self.get_sp(w, reg, g);
        }
    }
    fn get_sp(&mut self, w: bool, reg: u8, g: u32) {
        let from = Self::g(g);
        if from != R(reg) || !w {
            self.mov(w, reg, from);
        }
    }
    /// g = reg, 64 bits. 31 is SP.
    fn put_sp(&mut self, g: u32, reg: u8) {
        self.known[g as usize] = None;
        let to = Self::g(g);
        if to != R(reg) {
            self.mov_to(true, to, reg);
        }
    }
    fn put(&mut self, g: u32, reg: u8) {
        if g != 31 {
            self.put_sp(g, reg);
        }
    }
    /// The host register to compute g in: its home unless `not` is there, else rax.
    fn dst(g: u32, not: Rm) -> u8 {
        match HOME[g as usize] {
            MEM => RAX,
            h => match not {
                R(r) if r == h => RAX,
                _ => h,
            },
        }
    }
    fn set_const(&mut self, g: u32, v: u64) {
        if g == 31 {
            return;
        }
        match Self::g(g) {
            R(r) => self.mov_const(r, v),
            m if v as i32 as i64 as u64 == v => self.mov_mem_imm(m, v as i32),
            m => {
                self.mov_const(RAX, v);
                self.mov_to(true, m, RAX);
            }
        }
        self.known[g as usize] = Some(Known::Value(v));
    }
    /// reg = the address of the page + pc. Never changes EFLAGS. Clobbers rcx if pc is far.
    fn mov_pc(&mut self, reg: u8, pc: u64) {
        if let Some(page) = self.only {
            self.mov_const(reg, page.wrapping_add(pc));
            return;
        }
        self.mov(true, reg, field(STATE.page));
        if let Ok(d) = i32::try_from(pc as i64) {
            if d != 0 {
                self.lea(true, reg, Self::at(reg, d));
            }
        } else {
            self.mov_const(RCX, pc);
            self.lea(true, reg, I(reg, RCX, 1, 0));
        }
    }
    /// g = the address of the page + pc.
    fn set_pc(&mut self, g: u32, pc: u64) {
        if let Some(page) = self.only {
            self.set_const(g, page.wrapping_add(pc));
        } else if g != 31 {
            let t = Self::dst(g, M(0));
            self.mov_pc(t, pc);
            self.put_sp(g, t);
            self.known[g as usize] = Some(Known::InPage(pc));
        }
    }

    // --- flags ---

    /// Whether an instruction that can run from index i of the page on reads the flags that are
    /// set now.
    fn live(&self, mut i: i64, fuel: &mut u32) -> bool {
        loop {
            if !(0..1024).contains(&i) || *fuel == 0 {
                return true;
            }
            *fuel -= 1;
            let w = self.page[i as usize];
            let next = i + 1;
            match bits(w, 28, 25) {
                0b1000 | 0b1001 => {
                    let (class, s) = (bits(w, 25, 23), bits(w, 29, 29) == 1);
                    if class == 2 && s || class == 4 && bits(w, 30, 29) == 3 {
                        return false;
                    }
                }
                0b1010 | 0b1011 => {
                    if bits(w, 30, 26) == 0b00101 && w >> 31 == 0 {
                        i += sext(bits(w, 25, 0), 26);
                        continue;
                    }
                    let to = match bits(w, 30, 25) {
                        0b011010 => sext(bits(w, 23, 5), 19),
                        0b011011 => sext(bits(w, 18, 5), 14),
                        _ if w & 0xffff_f01f == 0xd503_201f => 1,
                        _ => return true,
                    };
                    if to != 1 && self.live(i + to, fuel) {
                        return true;
                    }
                }
                0b0101 | 0b1101 => {
                    let s = bits(w, 29, 29) == 1;
                    if bits(w, 28, 28) == 0 {
                        let sets = if bits(w, 24, 24) == 1 {
                            s
                        } else {
                            bits(w, 30, 29) == 3
                        };
                        if sets {
                            return false;
                        }
                    } else if matches!(bits(w, 24, 21), 0 | 2 | 4) {
                        return true;
                    }
                }
                0b0111 | 0b1111 => {
                    if bits(w, 28, 24) == 0b11110 && bits(w, 30, 29) == 0 && bits(w, 21, 21) == 1 {
                        match bits(w, 11, 10) {
                            1 | 3 => return true, // FCCMP, FCSEL
                            0 if bits(w, 15, 10) == 0b001000 => return false,
                            _ => {}
                        }
                    }
                }
                0b0100 | 0b0110 | 0b1100 | 0b1110 => {}
                _ => return true,
            }
            i = next;
        }
    }
    fn live_at(&self, pc: u64) -> bool {
        self.live(pc as i64 >> 2, &mut 32)
    }

    /// Clobbers rax, and leaves the flags in EFLAGS.
    fn save_flags(&mut self) {
        if self.fl == Fl::Borrow {
            self.c.push(0xf5); // cmc
            self.fl = Fl::Carry;
        }
        self.c.push(0x9f); // lahf
        self.op(0, false, 1, 0x90 | O, 0, R(RAX), true); // seto al
        self.mov_to(false, field(STATE.nzcv), RAX);
        self.saved = true;
    }
    /// EFLAGS is about to change.
    fn spill(&mut self, pc: u64) {
        if self.fl != Fl::State && !self.saved && self.live_at(pc) {
            self.save_flags();
        }
        self.fl = Fl::State;
    }
    fn flags_now(&mut self, fl: Fl) {
        self.fl = fl;
        self.saved = false;
    }

    /// The x86 condition that is true when A64 condition c is. May clobber rax.
    fn cond(&mut self, c: u32) -> u8 {
        if self.fl == Fl::State {
            let f = STATE.nzcv as i32 - BIAS;
            let (at, bit) = match c >> 1 {
                0 => (f + 1, 0x40),
                1 => (f + 1, 1),
                2 => (f + 1, 0x80),
                3 => (f, 1),
                4 => {
                    self.mov(false, RAX, M(f));
                    self.alui(false, AND, R(RAX), (F_C | F_Z) as i32);
                    self.alui(false, CMP, R(RAX), F_C as i32);
                    return E ^ (c & 1) as u8;
                }
                _ => {
                    self.mov(false, RAX, M(f));
                    self.c.extend([0x04, 0x7f, 0x9e]); // add al, 127: OF = V; sahf
                    self.fl = Fl::Carry;
                    self.saved = true;
                    return self.cond(c);
                }
            };
            self.op(0, false, 0, 0xf6, 0, M(at), false); // test byte [at], bit
            self.c.push(bit);
            return NE ^ (c & 1) as u8;
        }
        if c >> 1 == 4 && self.fl == Fl::Carry {
            self.c.push(0xf5);
            self.fl = Fl::Borrow;
        }
        let cc = match c >> 1 {
            0 => E,
            1 if self.fl == Fl::Carry => B,
            1 => AE,
            2 => S,
            3 => O,
            4 => A,
            5 => 13,
            _ => 15,
        };
        cc ^ (c & 1) as u8
    }

    // --- leaving ---

    fn site(&mut self, kind: Kind, pc: u64, refund: u32, at: usize) -> usize {
        self.sites.push(Site {
            kind,
            pc,
            refund,
            at,
        });
        self.site_base + self.sites.len() - 1
    }
    fn insn_pc(&self) -> u64 {
        self.pc + 4 * self.k as u64
    }
    fn jcc_cold(&mut self, cc: u8, cold: Cold) {
        self.c.extend([0x0f, 0x80 | cc, 0, 0, 0, 0]);
        self.cold.push((self.c.len(), cold));
    }
    /// Leaves the instruction to the emulator if cc holds.
    fn give_up(&mut self, cc: u8) {
        let site = self.site(Kind::Fallback, self.insn_pc(), self.n - self.k, 0);
        self.jcc_cold(cc, Cold::Site(site));
    }
    fn leave(&mut self, site: usize) {
        self.op(0, false, 0, 0xc7, 0, field(STATE.site), false);
        self.imm32(site as i32);
        self.op(0, false, 0, 0xff, 4, field(STATE.exit), false);
    }
    fn helper(&mut self, w: u32) {
        let s = self.site(Kind::Helper(w), 0, 0, 0);
        self.leave(s);
        let at = self.c.len();
        self.sites[s - self.site_base].at = at;
        self.known = [None; 32];
    }

    /// The address in rax is translated: rax + rcx is the host's. Clobbers rdx.
    fn translate(&mut self, write: bool, size: u32) {
        let retry = self.c.len();
        let entry = STATE.tlb as i32 - BIAS + if write { 16 } else { 0 };
        self.mov(false, RCX, R(RAX));
        self.shift(false, LSR, R(RCX), 7);
        self.alui(false, AND, R(RCX), ((1 << super::TLB_BITS) - 1) << 5);
        self.lea(true, RDX, Self::at(RAX, size as i32 - 1));
        self.alui(true, AND, R(RDX), -4096);
        self.alu(true, CMP, RDX, I(RBP, RCX, 1, entry));
        let site = self.site(
            Kind::Miss { write, size },
            self.insn_pc(),
            self.n - self.k,
            retry,
        );
        self.jcc_cold(NE, Cold::Site(site));
        self.mov(true, RCX, I(RBP, RCX, 1, entry + 8));
    }
    /// Leaves to the emulator unless the address in rax is a multiple of size.
    fn aligned(&mut self, size: u32) {
        if size > 1 {
            self.c.extend([0xa8, size as u8 - 1]); // test al, size-1
            self.give_up(NE);
        }
    }
    fn address(&mut self, rn: u32, imm: i64) {
        match self.known[rn as usize] {
            Some(Known::Value(v)) => {
                self.mov_const(RAX, v.wrapping_add(imm as u64));
                return;
            }
            Some(Known::InPage(pc)) => {
                self.mov_pc(RAX, pc.wrapping_add(imm as u64));
                return;
            }
            None => {}
        }
        match Self::g(rn) {
            R(r) if imm != 0 => self.lea(true, RAX, Self::at(r, imm as i32)),
            _ => {
                self.get_sp(true, RAX, rn);
                if imm != 0 {
                    self.alui(true, ADD, R(RAX), imm as i32);
                }
            }
        }
    }
    fn write_back(&mut self, rn: u32, imm: i64) {
        self.known[rn as usize] = None;
        self.alui(true, ADD, Self::g(rn), imm as i32);
    }

    /// Jumps to the pc in rax through the jump cache.
    fn dispatch(&mut self) {
        self.irq(Cold::Lookup);
        // As jump_slot
        self.mov(true, RCX, R(RAX));
        self.shift(true, LSR, R(RCX), super::JUMP_MIX);
        self.alu(false, XOR, RCX, R(RAX));
        self.alui(false, AND, R(RCX), ((1 << super::JUMP_BITS) - 1) << 2);
        self.mov(true, RDX, field(STATE.jumps));
        self.slot(0, Cold::Second);
    }
    /// Goes to the code in this place of the slot at rdx + 4 * rcx if it is of the pc in rax.
    fn slot(&mut self, place: i32, other: Cold) {
        self.alu(true, CMP, RAX, I(RDX, RCX, 4, 16 * place));
        self.jcc_cold(NE, other);
        self.alui(true, AND, R(RAX), -4096);
        self.mov_to(true, field(STATE.page), RAX);
        let to = I(RDX, RCX, 4, 16 * place + 8);
        self.op(0, false, 0, 0xff, 4, to, false);
    }
    fn irq(&mut self, c: Cold) {
        self.mov(true, RDX, field(STATE.irq));
        self.alui(false, CMP, Self::at(RDX, 0), 0);
        self.jcc_cold(NE, c);
    }
    fn jump(&mut self, target: u64) {
        if target >> 12 != self.pc >> 12 {
            self.mov_pc(RAX, target);
            self.dispatch();
            return;
        }
        if target <= self.insn_pc() {
            self.irq(Cold::LookupAt(target));
        }
        // Patched into a jump once the target is translated.
        let at = self.c.len();
        let site = self.site(Kind::Link, target, 0, at);
        self.leave(site);
    }
    fn conditional(&mut self, cc: u8, target: u64) {
        let refund = self.n - self.k - 1;
        let (fl, saved) = (self.fl, self.saved);
        self.jcc_cold(
            cc,
            Cold::Taken {
                target,
                refund,
                fl,
                saved,
            },
        );
    }
    fn lookup(&mut self) {
        self.mov_to(true, field(STATE.pc), RAX);
        let site = self.site(Kind::Lookup, 0, 0, 0);
        self.leave(site);
    }

    fn finish(mut self) -> Block {
        let mut i = 0;
        while i < self.cold.len() {
            let at = self.cold[i].0;
            let d = (self.c.len() - at) as i32;
            self.c[at - 4..at].copy_from_slice(&d.to_le_bytes());
            match std::mem::replace(&mut self.cold[i].1, Cold::Lookup) {
                Cold::Site(s) => self.leave(s),
                Cold::Taken {
                    target,
                    refund,
                    fl,
                    saved,
                } => {
                    (self.fl, self.saved) = (fl, saved);
                    self.spill(target);
                    if refund > 0 {
                        self.alui(true, ADD, R(LEFT), refund as i32);
                    }
                    self.jump(target);
                }
                Cold::LookupAt(pc) => {
                    self.mov_pc(RAX, pc);
                    self.lookup();
                }
                Cold::Second => self.slot(1, Cold::Lookup),
                Cold::Lookup => self.lookup(),
            }
            i += 1;
        }
        Block {
            code: self.c,
            sites: self.sites,
        }
    }

    // --- instructions ---

    /// Emits instruction w; says whether the block ends with it. None: not translated.
    fn insn(&mut self, w: u32) -> Option<bool> {
        // These use the flags where they are, or do not touch EFLAGS.
        let keeps = w >> 24 == 0x54
            || bits(w, 28, 21) == 0b1101_0100
            || (bits(w, 28, 21) == 0b1101_0010 && bits(w, 29, 29) == 1)
            || (w >> 24 == 0x1e && bits(w, 21, 21) == 1 && bits(w, 11, 10) == 3)
            || bits(w, 28, 24) == 0b10000
            || (bits(w, 28, 23) == 0b100101 && bits(w, 30, 29) != 3);
        if !keeps {
            self.spill(self.insn_pc());
        }
        match bits(w, 28, 25) {
            0b1000 | 0b1001 => self.dp_imm(w)?,
            0b1010 | 0b1011 => return self.branch(w),
            0b0101 | 0b1101 => self.dp_reg(w)?,
            0b0111 | 0b1111 => self.simd(w)?,
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.memory(w)?,
            _ => return None,
        }
        Some(false)
    }

    /// d = n op m for the operations that also set flags if `s`. `d` and `n` say whether 31 is
    /// SP there. For SUB the flags are those of a borrow.
    #[allow(clippy::too_many_arguments)]
    fn arith(
        &mut self,
        w: bool,
        op: u8,
        s: bool,
        d: (u32, bool),
        n: (u32, bool),
        m: Result<Rm, i32>,
    ) {
        let discard = d.0 == 31 && !d.1;
        if discard && !s {
            return;
        }
        let nr = if n.0 == 31 && !n.1 {
            None
        } else {
            Some(Self::g(n.0))
        };
        if discard && (op == SUB || op == AND) {
            // cmp, test
            match (nr, m) {
                (Some(nr), Err(imm)) if op == SUB => self.alui(w, CMP, nr, imm),
                (Some(nr), Err(imm)) => {
                    self.op(0, w, 0, 0xf7, 0, nr, false);
                    self.imm32(imm);
                }
                (nr, m) => {
                    let r = match nr {
                        Some(R(r)) => r,
                        _ => {
                            match nr {
                                Some(nr) => self.mov(w, RAX, nr),
                                None => self.mov_const(RAX, 0),
                            }
                            RAX
                        }
                    };
                    match (op, m) {
                        (SUB, Ok(m)) => self.alu(w, CMP, r, m),
                        (_, Ok(m)) => self.op(0, w, 0, 0x85, r, m, false),
                        (_, Err(imm)) => self.alui(w, if op == SUB { CMP } else { AND }, R(r), imm),
                    }
                }
            }
        } else {
            let t = if discard {
                RAX
            } else {
                Self::dst(d.0, m.unwrap_or(M(0)))
            };
            match nr {
                None => self.mov_const(t, 0),
                Some(nr) if nr == R(t) => {}
                Some(nr) => self.mov(w, t, nr),
            }
            match m {
                Ok(m) => self.alu(w, op, t, m),
                Err(imm) => self.alui(w, op, R(t), imm),
            }
            if !discard {
                self.put_sp(d.0, t);
            }
        }
        if s {
            self.flags_now(if op == SUB { Fl::Borrow } else { Fl::Carry });
        }
    }

    fn dp_imm(&mut self, w: u32) -> Option<()> {
        let sf = w >> 31 == 1;
        let (d, n) = (w & 31, bits(w, 9, 5));
        match bits(w, 25, 23) {
            0b000 | 0b001 => {
                let imm = sext(bits(w, 23, 5) << 2 | bits(w, 30, 29), 21);
                let v = if sf {
                    (imm as u64) << 12
                } else {
                    self.insn_pc().wrapping_add(imm as u64)
                };
                self.set_pc(d, v);
            }
            0b010 => {
                let imm = (bits(w, 21, 10) << (12 * bits(w, 22, 22))) as i32;
                let (sub, s) = (bits(w, 30, 30) == 1, bits(w, 29, 29) == 1);
                if let Some(v) = self.known[n as usize]
                    && !s
                    && sf
                {
                    let imm = if sub { -(imm as i64) } else { imm as i64 };
                    if d != 31 {
                        match v {
                            Known::Value(v) => self.set_const(d, v.wrapping_add(imm as u64)),
                            Known::InPage(pc) => self.set_pc(d, pc.wrapping_add(imm as u64)),
                        }
                        return Some(());
                    }
                }
                let op = if sub { SUB } else { ADD };
                self.arith(sf, op, s, (d, !s), (n, true), Err(imm));
            }
            0b100 => {
                let mask = bitmask(bits(w, 22, 22), bits(w, 21, 16), bits(w, 15, 10), sf)?;
                let opc = bits(w, 30, 29);
                let op = [AND, OR, XOR, AND][opc as usize];
                let fits = if sf {
                    mask as i32 as i64 as u64 == mask
                } else {
                    true
                };
                let m = if fits {
                    Err(mask as i32)
                } else {
                    self.mov_const(RCX, mask);
                    Ok(R(RCX))
                };
                if n == 31 && opc == 1 && d != 31 {
                    self.set_const(d, mask);
                    return Some(());
                }
                self.arith(sf, op, opc == 3, (d, opc != 3), (n, false), m);
            }
            0b101 => {
                let (opc, hw) = (bits(w, 30, 29), bits(w, 22, 21));
                if opc == 1 || (!sf && hw > 1) {
                    return None;
                }
                let imm = (bits(w, 20, 5) as u64) << (16 * hw);
                let cut = |v: u64| if sf { v } else { v as u32 as u64 };
                if opc != 3 {
                    self.set_const(d, cut(if opc == 0 { !imm } else { imm }));
                } else if d != 31 {
                    let hole = !(0xffff << (16 * hw));
                    if let Some(Known::Value(v)) = self.known[d as usize] {
                        self.set_const(d, cut(v & hole | imm));
                        return Some(());
                    }
                    self.get(sf, RAX, d);
                    self.mov_const(RCX, hole);
                    self.alu(true, AND, RAX, R(RCX));
                    self.mov_const(RCX, imm);
                    self.alu(true, OR, RAX, R(RCX));
                    self.put(d, RAX);
                }
            }
            0b110 => {
                let (opc, r, s) = (bits(w, 30, 29), bits(w, 21, 16), bits(w, 15, 10));
                if opc == 3 || (bits(w, 22, 22) == 1) != sf || (!sf && (r > 31 || s > 31)) {
                    return None;
                }
                if d == 31 {
                    return Some(());
                }
                self.bitfield(sf, opc, d, n, r, s);
            }
            0b111 => {
                let lsb = bits(w, 15, 10);
                if bits(w, 30, 29) != 0
                    || bits(w, 21, 21) != 0
                    || (bits(w, 22, 22) == 1) != sf
                    || (!sf && lsb > 31)
                {
                    return None;
                }
                let m = bits(w, 20, 16);
                self.get(sf, RAX, m);
                if m == n {
                    self.shift(sf, ROR, R(RAX), lsb);
                } else if lsb != 0 {
                    self.get(sf, RCX, n);
                    self.op(0, sf, 1, 0xac, RCX, R(RAX), false); // shrd
                    self.c.push(lsb as u8);
                }
                self.put(d, RAX);
            }
            _ => return None,
        }
        Some(())
    }

    fn bitfield(&mut self, sf: bool, opc: u32, d: u32, n: u32, r: u32, s: u32) {
        let size = if sf { 64 } else { 32 };
        if opc == 1 {
            // BFM: the field goes to rax, the rest of d to rcx.
            let (width, pos) = if s >= r {
                (s - r + 1, 0)
            } else {
                (s + 1, size - r)
            };
            let mask = if width == 64 { !0 } else { (1u64 << width) - 1 };
            self.get(sf, RAX, n);
            if s >= r {
                self.shift(sf, LSR, R(RAX), r);
            }
            self.mov_const(RDX, mask);
            self.alu(true, AND, RAX, R(RDX));
            self.shift(true, LSL, R(RAX), pos);
            self.mov_const(RDX, !(mask << pos));
            self.get(sf, RCX, d);
            self.alu(true, AND, RCX, R(RDX));
            self.alu(true, OR, RAX, R(RCX));
            self.put(d, RAX);
            return;
        }
        let signed = opc == 0;
        let t = Self::dst(d, M(0));
        if r == 0 && matches!(s, 7 | 15 | 31) && n != 31 && (sf || s != 31) {
            self.read((s + 1) / 8, signed, sf, t, Self::g(n));
            self.put(d, t);
            return;
        }
        let up = size - 1 - s;
        let down = if s >= r { up + r } else { r - s - 1 };
        self.get(sf, t, n);
        self.shift(sf, LSL, R(t), up);
        self.shift(sf, if signed { ASR } else { LSR }, R(t), down);
        self.put(d, t);
    }

    /// The second operand of a shifted-register instruction; rcx if it has to be computed.
    fn shifted(&mut self, w: bool, m: u32, kind: u32, by: u32, invert: bool) -> Rm {
        if m != 31 && by == 0 && !invert {
            return Self::g(m);
        }
        self.get(w, RCX, m);
        if m != 31 {
            self.shift(w, kind, R(RCX), by);
        }
        if invert {
            self.op(0, w, 0, 0xf7, 2, R(RCX), false); // not
        }
        R(RCX)
    }
    /// reg = m extended by option.
    fn extended(&mut self, reg: u8, m: u32, option: u32) {
        if m == 31 {
            self.mov_const(reg, 0);
        } else {
            self.read(1 << (option & 3), option > 3, true, reg, Self::g(m));
        }
    }

    fn dp_reg(&mut self, w: u32) -> Option<()> {
        let sf = w >> 31 == 1;
        let (d, n, m) = (w & 31, bits(w, 9, 5), bits(w, 20, 16));
        let opc = bits(w, 30, 29);
        if bits(w, 28, 28) == 0 {
            let (kind, by) = (bits(w, 23, 22), bits(w, 15, 10));
            if bits(w, 24, 24) == 0 {
                if !sf && by > 31 {
                    return None;
                }
                let invert = bits(w, 21, 21) == 1;
                if opc == 1 && n == 31 && !invert && by == 0 {
                    // MOV
                    if m == 31 {
                        self.set_const(d, 0);
                    } else if d != 31 {
                        let t = Self::dst(d, M(0));
                        self.get(sf, t, m);
                        self.put(d, t);
                    }
                    return Some(());
                }
                let op = [AND, OR, XOR, AND][opc as usize];
                let m = self.shifted(sf, m, kind, by, invert);
                self.arith(sf, op, opc == 3, (d, false), (n, false), Ok(m));
                return Some(());
            }
            let (sub, s) = (opc & 2 != 0, opc & 1 != 0);
            let op = if sub { SUB } else { ADD };
            if bits(w, 21, 21) == 0 {
                if kind == 3 || (!sf && by > 31) {
                    return None;
                }
                if !sub
                    && !s
                    && kind == LSL
                    && by < 4
                    && d != 31
                    && n != 31
                    && m != 31
                    && let (R(a), R(b)) = (Self::g(n), Self::g(m))
                {
                    let t = Self::dst(d, M(0));
                    self.lea(sf, t, I(a, b, 1 << by, 0));
                    self.put(d, t);
                    return Some(());
                }
                let m = self.shifted(sf, m, kind, by, false);
                self.arith(sf, op, s, (d, false), (n, false), Ok(m));
            } else {
                let by = bits(w, 12, 10);
                if kind != 0 || by > 4 {
                    return None;
                }
                self.extended(RCX, m, bits(w, 15, 13));
                self.shift(true, LSL, R(RCX), by);
                self.arith(sf, op, s, (d, !s), (n, true), Ok(R(RCX)));
            }
            return Some(());
        }
        match bits(w, 24, 21) {
            0b0000 if bits(w, 15, 10) == 0 => {
                // ADC, SBC
                let (sub, s) = (opc & 2 != 0, opc & 1 != 0);
                self.get(sf, RAX, n);
                self.get(sf, RCX, m);
                self.op(0, false, 1, 0xba, 4, field(STATE.nzcv), false); // bt
                self.c.push(8);
                if sub {
                    self.c.push(0xf5);
                }
                self.alu(sf, if sub { SBB } else { ADC }, RAX, R(RCX));
                self.put(d, RAX);
                if s {
                    self.flags_now(if sub { Fl::Borrow } else { Fl::Carry });
                }
            }
            0b0010 if bits(w, 29, 29) == 1 && bits(w, 10, 10) == 0 && bits(w, 4, 4) == 0 => {
                // CCMN, CCMP
                let c = bits(w, 15, 12);
                let skip = if c < 14 {
                    let cc = self.cond(c);
                    Some(self.skip(cc ^ 1))
                } else {
                    None
                };
                let sub = opc & 2 != 0;
                self.get(sf, RAX, n);
                let op = if sub { CMP } else { ADD };
                if bits(w, 11, 11) == 1 {
                    self.alui(sf, op, R(RAX), m as i32);
                } else {
                    self.get(sf, RCX, m);
                    self.alu(sf, op, RAX, R(RCX));
                }
                self.fl = if sub { Fl::Borrow } else { Fl::Carry };
                self.save_flags();
                if let Some(skip) = skip {
                    let done = self.skip_always();
                    self.land(skip);
                    self.op(0, false, 0, 0xc7, 0, field(STATE.nzcv), false);
                    self.imm32(flags_in((w & 15) << 28) as i32);
                    self.land(done);
                    self.fl = Fl::State;
                }
            }
            0b0100 if bits(w, 29, 29) == 0 && bits(w, 11, 11) == 0 => {
                // CSEL, CSINC, CSINV, CSNEG
                self.get(sf, RCX, m);
                let (inv, inc) = (bits(w, 30, 30) == 1, bits(w, 10, 10) == 1);
                if inv {
                    self.op(0, sf, 0, 0xf7, 2, R(RCX), false);
                }
                if inc {
                    self.lea(sf, RCX, Self::at(RCX, 1));
                }
                let from = if n == 31 {
                    self.mov_const(RDX, 0);
                    R(RDX)
                } else {
                    Self::g(n)
                };
                let c = bits(w, 15, 12);
                if c < 14 {
                    let cc = self.cond(c);
                    self.cmov(sf, cc, RCX, from);
                } else {
                    self.mov(sf, RCX, from);
                }
                self.put(d, RCX);
            }
            0b0110 if bits(w, 29, 29) == 0 => return self.one_or_two(w, sf, d, n, m),
            0b1000 if bits(w, 30, 29) == 0 => {
                self.get(sf, RCX, m);
                if n == 31 {
                    self.mov_const(RCX, 0);
                } else {
                    self.op(0, sf, 1, 0xaf, RCX, Self::g(n), false); // imul
                }
                self.accumulate(sf, w, d);
            }
            0b1001 | 0b1101 if sf && bits(w, 30, 29) == 0 => {
                let signed = bits(w, 23, 23) == 0;
                self.extended(RCX, m, if signed { 6 } else { 2 });
                self.extended(RAX, n, if signed { 6 } else { 2 });
                self.op(0, true, 1, 0xaf, RCX, R(RAX), false);
                self.accumulate(true, w, d);
            }
            0b1010 | 0b1110 if sf && bits(w, 30, 29) == 0 && bits(w, 15, 10) == 31 => {
                self.get(true, RAX, n);
                self.get(true, RCX, m);
                let ext = if bits(w, 23, 23) == 1 { 4 } else { 5 };
                self.op(0, true, 0, 0xf7, ext, R(RCX), false);
                self.put(d, RDX);
            }
            _ => return None,
        }
        Some(())
    }

    /// d = a +- rcx
    fn accumulate(&mut self, sf: bool, w: u32, d: u32) {
        let (a, sub) = (bits(w, 14, 10), bits(w, 15, 15) == 1);
        if a == 31 && !sub {
            self.put(d, RCX);
        } else {
            self.get(sf, RAX, a);
            self.alu(sf, if sub { SUB } else { ADD }, RAX, R(RCX));
            self.put(d, RAX);
        }
    }

    fn one_or_two(&mut self, w: u32, sf: bool, d: u32, n: u32, m: u32) -> Option<()> {
        let op = bits(w, 15, 10);
        if bits(w, 30, 30) == 0 {
            match op {
                2 | 3 => {
                    self.get(sf, RCX, m);
                    self.mov_const(RAX, 0);
                    self.op(0, sf, 0, 0x85, RCX, R(RCX), false);
                    let zero = self.skip(E);
                    self.get(sf, RAX, n);
                    if op == 2 {
                        self.mov_const(RDX, 0);
                        self.op(0, sf, 0, 0xf7, 6, R(RCX), false);
                    } else {
                        // -1 apart: x86 traps where the quotient overflows.
                        self.alui(sf, CMP, R(RCX), -1);
                        let neg = self.skip(E);
                        if sf {
                            self.c.push(0x48);
                        }
                        self.c.push(0x99);
                        self.op(0, sf, 0, 0xf7, 7, R(RCX), false);
                        let done = self.skip_always();
                        self.land(neg);
                        self.op(0, sf, 0, 0xf7, 3, R(RAX), false);
                        self.land(done);
                    }
                    self.land(zero);
                    self.put(d, RAX);
                }
                8..=10 => {
                    self.get(sf, RCX, m);
                    if n == 31 {
                        self.mov_const(RAX, 0);
                    } else {
                        // shlx, shrx, sarx
                        let pp = [1, 3, 2][op as usize - 8];
                        self.vex(pp, 2, sf, 0xf7, RAX, RCX, Self::g(n));
                    }
                    self.put(d, RAX);
                }
                11 => {
                    self.get(sf, RCX, m);
                    self.get(sf, RAX, n);
                    self.op(0, sf, 0, 0xd3, 1, R(RAX), false);
                    if !sf {
                        self.mov(false, RAX, R(RAX));
                    }
                    self.put(d, RAX);
                }
                20..=23 if (op == 23) == sf => {
                    self.get(false, RAX, n);
                    self.get(true, RCX, m);
                    if op == 21 {
                        self.c.push(0x66);
                    }
                    let opc = if op == 20 { 0xf0 } else { 0xf1 };
                    self.op(0xf2, sf, 2, opc, RAX, R(RCX), op == 20);
                    self.put(d, RAX);
                }
                16..=19 if (op == 19) == sf => self.helper(w),
                _ => return None,
            }
            return Some(());
        }
        if m != 0 || op > 5 || (!sf && op == 3) {
            return None;
        }
        self.get(sf, RAX, n);
        let swap = |a: &mut Self| {
            if sf {
                a.c.push(0x48);
            }
            a.c.extend([0x0f, 0xc8]);
        };
        // Swaps neighbouring groups of bits.
        let groups = |a: &mut Self, by: u32, mask: u64| {
            let mask = if sf { mask } else { mask as u32 as u64 };
            a.mov(sf, RCX, R(RAX));
            a.shift(sf, LSR, R(RAX), by);
            a.mov_const(RDX, mask);
            a.alu(sf, AND, RAX, R(RDX));
            a.alu(sf, AND, RCX, R(RDX));
            a.shift(sf, LSL, R(RCX), by);
            a.alu(sf, OR, RAX, R(RCX));
        };
        match op {
            0 => {
                swap(self);
                groups(self, 4, 0x0f0f_0f0f_0f0f_0f0f);
                groups(self, 2, 0x3333_3333_3333_3333);
                groups(self, 1, 0x5555_5555_5555_5555);
            }
            1 => groups(self, 8, 0x00ff_00ff_00ff_00ff),
            2 if sf => {
                swap(self);
                self.shift(true, ROR, R(RAX), 32);
            }
            2 | 3 => swap(self),
            _ => {
                if op == 5 {
                    self.mov(sf, RCX, R(RAX));
                    self.shift(sf, ASR, R(RCX), 1);
                    self.alu(sf, XOR, RAX, R(RCX));
                }
                self.op(0xf3, sf, 1, 0xbd, RAX, R(RAX), false); // lzcnt
                if op == 5 {
                    self.alui(sf, SUB, R(RAX), 1);
                }
            }
        }
        self.put(d, RAX);
        Some(())
    }

    fn branch(&mut self, w: u32) -> Option<bool> {
        let pc = self.insn_pc();
        let to = |v: i64| pc.wrapping_add((v << 2) as u64);
        let rt = w & 31;
        if bits(w, 30, 26) == 0b00101 {
            if w >> 31 == 1 {
                self.set_pc(30, pc + 4);
            }
            self.jump(to(sext(bits(w, 25, 0), 26)));
            return Some(true);
        }
        if bits(w, 30, 25) == 0b011010 {
            let (sf, nz) = (w >> 31 == 1, bits(w, 24, 24) as u8);
            match if rt == 31 { None } else { Some(Self::g(rt)) } {
                Some(R(r)) => self.op(0, sf, 0, 0x85, r, R(r), false),
                Some(m) => self.alui(sf, CMP, m, 0),
                None => {
                    self.mov_const(RAX, 0);
                    self.op(0, sf, 0, 0x85, RAX, R(RAX), false);
                }
            }
            self.conditional(E ^ nz, to(sext(bits(w, 23, 5), 19)));
            return Some(false);
        }
        if bits(w, 30, 25) == 0b011011 {
            let (bit, nz) = (w >> 31 << 5 | bits(w, 23, 19), bits(w, 24, 24) as u8);
            let r = if rt == 31 {
                self.mov_const(RAX, 0);
                R(RAX)
            } else {
                Self::g(rt)
            };
            self.op(0, true, 1, 0xba, 4, r, false); // bt
            self.c.push(bit as u8);
            self.conditional(AE ^ nz, to(sext(bits(w, 18, 5), 14)));
            return Some(false);
        }
        if w >> 24 == 0x54 && w & 0x10 == 0 {
            let target = to(sext(bits(w, 23, 5), 19));
            if w & 15 >= 14 {
                self.spill(pc);
                let refund = self.n - self.k - 1;
                if refund > 0 {
                    self.alui(true, ADD, R(LEFT), refund as i32);
                }
                self.jump(target);
                return Some(true);
            }
            let cc = self.cond(w & 15);
            self.conditional(cc, target);
            return Some(false);
        }
        // BR, BLR, RET
        if matches!(w & 0xffff_fc1f, 0xD61F_0000 | 0xD63F_0000 | 0xD65F_0000) {
            let link = w & 0xffff_fc1f == 0xD63F_0000;
            let g = bits(w, 9, 5);
            if link && g == 30 {
                return None;
            }
            if link {
                self.set_pc(30, pc + 4);
            }
            self.get(true, RAX, g);
            self.dispatch();
            return Some(true);
        }
        match w & !31 {
            0xD53B_D040 => {
                // MRS TPIDR_EL0
                self.mov(true, RAX, field(STATE.tpidr));
                self.put(rt, RAX);
            }
            0xD51B_D040 => {
                self.get(true, RAX, rt);
                self.mov_to(true, field(STATE.tpidr), RAX);
            }
            0xD53B_00E0 => self.set_const(rt, 4), // DCZID_EL0: 64-byte blocks
            0xD50B_7420 => {
                // DC ZVA
                self.get(true, RAX, rt);
                self.alui(true, AND, R(RAX), -64);
                self.translate(true, 64);
                self.vop(0xef, 0, 0, 0);
                for i in 0..4 {
                    self.vex(2, 1, false, 0x7f, 0, 0, I(RAX, RCX, 1, 16 * i));
                }
            }
            _ if w & 0xffff_f01f == 0xD503_201F => {} // hints
            // DMB, DSB: x86 only ever lets a load pass an earlier store.
            _ if matches!(w & 0xffff_f0ff, 0xD503_30BF | 0xD503_309F) => {
                if w >> 8 & 3 == 3 || w >> 8 & 3 == 0 {
                    self.fence();
                }
            }
            _ => return None,
        }
        Some(false)
    }

    fn fence(&mut self) {
        self.c.extend([0xf0, 0x83, 0x0c, 0x24, 0x00]); // lock or dword [rsp], 0
    }

    // --- memory ---

    fn memory(&mut self, w: u32) -> Option<()> {
        let (rn, rt) = (bits(w, 9, 5), w & 31);
        let v = bits(w, 26, 26) == 1;
        match (bits(w, 29, 27), bits(w, 25, 24)) {
            (0b001, 0b00) if !v => self.exclusive(w),
            (0b001, 0b00 | 0b01) if v && w >> 31 == 0 => self.structures(w),
            (0b011, 0b00) => {
                let opc = w >> 30;
                let at = self
                    .insn_pc()
                    .wrapping_add((sext(bits(w, 23, 5), 19) << 2) as u64);
                let size = match (v, opc) {
                    (false, 3) => return Some(()), // PRFM
                    (true, 3) => return None,
                    (false, 2) => 4,
                    _ => 4 << opc,
                };
                self.mov_pc(RAX, at);
                self.translate(false, size);
                self.transfer(size, v, rt, true, !v && opc == 2, true, 0);
                Some(())
            }
            (0b101, 0b00 | 0b01) => self.pair(w),
            (0b111, form) => {
                let (size, opc) = (w >> 30, bits(w, 23, 22));
                if form > 1 {
                    return None;
                }
                let kind = bits(w, 11, 10);
                let reg = bits(w, 21, 21);
                if form == 0 && reg == 1 && kind == 0 {
                    return if !v { self.atomic(w) } else { None };
                }
                let (scale, load, signed) = if v {
                    let scale = (opc >> 1) << 2 | size;
                    if scale > 4 {
                        return None;
                    }
                    (scale, opc & 1 == 1, false)
                } else {
                    if size == 3 && opc >= 2 {
                        let prfm = opc == 2 && !(form == 0 && reg == 0 && kind != 0);
                        return if prfm { Some(()) } else { None };
                    }
                    if size == 2 && opc == 3 {
                        return None;
                    }
                    (size, opc != 0, opc >= 2)
                };
                let mut after = None;
                if form == 1 {
                    self.address(rn, (bits(w, 21, 10) << scale) as i64);
                } else if reg == 1 {
                    let ext = bits(w, 15, 13);
                    if kind != 2 || ext & 2 == 0 {
                        return None;
                    }
                    let mut shift = bits(w, 12, 12) * scale;
                    let m = bits(w, 20, 16);
                    let index = match (ext & 3, Self::g(m)) {
                        (3, R(r)) if m != 31 && shift < 4 => r,
                        _ => {
                            self.extended(RCX, m, ext);
                            if shift == 4 {
                                self.shift(true, LSL, R(RCX), 4);
                                shift = 0;
                            }
                            RCX
                        }
                    };
                    let base = match Self::g(rn) {
                        R(r) => r,
                        b => {
                            self.mov(true, RAX, b);
                            RAX
                        }
                    };
                    self.lea(true, RAX, I(base, index, 1 << shift, 0));
                } else {
                    let imm = sext(bits(w, 20, 12), 9);
                    if kind == 2 || (kind != 0 && !v && rt == rn && rn != 31) {
                        return None;
                    }
                    self.address(rn, if kind == 1 { 0 } else { imm });
                    if kind != 0 {
                        after = Some(imm);
                    }
                }
                self.translate(!load, 1 << scale);
                self.transfer(1 << scale, v, rt, load, signed, opc == 2, 0);
                if let Some(imm) = after {
                    self.write_back(rn, imm);
                }
                Some(())
            }
            _ => None,
        }
    }

    /// Loads or stores rt at rax + rcx + disp, which stay as they are. Clobbers rdx and xmm0.
    #[allow(clippy::too_many_arguments)]
    fn transfer(
        &mut self,
        size: u32,
        v: bool,
        rt: u32,
        load: bool,
        signed: bool,
        w: bool,
        disp: i32,
    ) {
        let at = I(RAX, RCX, 1, disp);
        match (v, load) {
            (true, true) => {
                match size {
                    16 => self.vload(0, at),
                    8 => self.vex(2, 1, false, 0x7e, 0, 0, at),
                    4 => self.vex(1, 1, false, 0x6e, 0, 0, at),
                    _ => {
                        self.read(size, false, false, RDX, at);
                        self.vex(1, 1, false, 0x6e, 0, 0, R(RDX));
                    }
                }
                self.vput(rt, 0);
            }
            (true, false) if size == 16 => {
                self.vload(0, M(vreg(rt)));
                self.vex(2, 1, false, 0x7f, 0, 0, at);
            }
            (true, false) => {
                self.mov(size == 8, RDX, M(vreg(rt)));
                self.write(size, at, RDX);
            }
            (false, true) => {
                let t = match HOME[rt as usize] {
                    MEM => RDX,
                    _ if rt == 31 => RDX,
                    r => r,
                };
                self.read(size, signed, w, t, at);
                self.put(rt, t);
            }
            (false, false) => {
                let r = match Self::g(rt) {
                    R(r) if rt != 31 => r,
                    _ => {
                        self.get(true, RDX, rt);
                        RDX
                    }
                };
                self.write(size, at, r);
            }
        }
    }

    fn pair(&mut self, w: u32) -> Option<()> {
        let (opc, v, mode, load) = (
            w >> 30,
            bits(w, 26, 26) == 1,
            bits(w, 24, 23),
            bits(w, 22, 22) == 1,
        );
        let (rt2, rn, rt) = (bits(w, 14, 10), bits(w, 9, 5), w & 31);
        if opc == 3 || (!v && opc == 1 && (!load || mode == 0)) {
            return None;
        }
        let wb = mode & 1 == 1;
        if wb && !v && rn != 31 && (rn == rt || rn == rt2) {
            return None;
        }
        if load && rt == rt2 {
            return None;
        }
        let size = if v {
            4 << opc
        } else if opc == 2 {
            8
        } else {
            4
        };
        let imm = sext(bits(w, 21, 15), 7) * size as i64;
        self.address(rn, if mode == 1 { 0 } else { imm });
        self.translate(!load, 2 * size);
        let signed = !v && opc == 1;
        self.transfer(size, v, rt, load, signed, signed, 0);
        self.transfer(size, v, rt2, load, signed, signed, size as i32);
        if wb {
            self.write_back(rn, imm);
        }
        Some(())
    }

    fn structures(&mut self, w: u32) -> Option<()> {
        let (rn, rm, rt) = (bits(w, 9, 5), bits(w, 20, 16), w & 31);
        let (q, load, post) = (bits(w, 30, 30), bits(w, 22, 22) == 1, bits(w, 23, 23) == 1);
        if !post && rm != 0 {
            return None;
        }
        let bytes;
        if bits(w, 24, 24) == 0 {
            let regs = match bits(w, 15, 12) {
                0b0010 => 4,
                0b0110 => 3,
                0b0111 => 1,
                0b1010 => 2,
                _ => return None,
            };
            if bits(w, 21, 21) == 1 {
                return None;
            }
            let each = 8 << q;
            bytes = regs * each;
            self.address(rn, 0);
            self.translate(!load, bytes);
            for i in 0..regs {
                let disp = (i * each) as i32;
                self.transfer(each, true, (rt + i) & 31, load, false, false, disp);
            }
        } else {
            let (op, s, size) = (bits(w, 15, 13), bits(w, 12, 12), bits(w, 11, 10));
            if op & 1 == 1 || bits(w, 21, 21) == 1 {
                return None; // more than one register
            }
            let at = q << 3 | s << 2 | size;
            let (elem, index) = match (op >> 1, size) {
                (0, _) => (1, at),
                (1, 0 | 2) => (2, at >> 1),
                (2, 0) => (4, at >> 2),
                (2, 1) if s == 0 => (8, at >> 3),
                (3, _) if load && s == 0 => (1 << size, 0),
                _ => return None,
            };
            bytes = elem;
            self.address(rn, 0);
            self.translate(!load, bytes);
            let host = I(RAX, RCX, 1, 0);
            if op >> 1 == 3 {
                let opc = [0x78, 0x79, 0x58, 0x59][size as usize];
                self.vex(1, 2, false, opc, 0, 0, host);
                self.vend(rt, 0, q == 1);
            } else {
                let lane = M(vreg(rt) + (index * elem) as i32);
                let (from, to) = if load { (host, lane) } else { (lane, host) };
                self.read(elem, false, false, RDX, from);
                self.write(elem, to, RDX);
            }
        }
        if post {
            if rm == 31 {
                self.write_back(rn, bytes as i64);
            } else {
                self.get(true, RAX, rm);
                self.known[rn as usize] = None;
                self.op(0, true, 0, 0x01, RAX, Self::g(rn), false);
            }
        }
        Some(())
    }

    /// rdx = the host address, after `translate`.
    fn host_addr(&mut self) {
        self.lea(true, RDX, I(RAX, RCX, 1, 0));
    }
    /// `lock` and the size's prefix and opcode for reg at [rdx].
    fn locked(&mut self, size: u32, map: u8, opc: u8, reg: u8) {
        self.c.push(0xf0);
        let (pre, opc) = match size {
            1 => (0, opc),
            2 => (0x66, opc | 1),
            _ => (0, opc | 1),
        };
        self.op(pre, size == 8, map, opc, reg, Self::at(RDX, 0), false);
    }

    fn atomic(&mut self, w: u32) -> Option<()> {
        let (size, rs, rn, rt) = (1 << (w >> 30), bits(w, 20, 16), bits(w, 9, 5), w & 31);
        let op = bits(w, 15, 12);
        let ldapr = op == 0b1100 && rs == 31 && bits(w, 23, 22) == 2;
        if !ldapr && !matches!(op, 0..=3 | 8) {
            return None;
        }
        self.address(rn, 0);
        self.aligned(size);
        self.translate(!ldapr, size);
        if ldapr {
            self.transfer(size, false, rt, true, false, false, 0);
            return Some(());
        }
        self.host_addr();
        self.get(true, RCX, rs);
        match op {
            0 => {
                self.locked(size, 1, 0xc0, RCX); // xadd
                self.read(size, false, false, RAX, R(RCX));
            }
            8 => {
                self.locked(size, 0, 0x86, RCX); // xchg
                self.read(size, false, false, RAX, R(RCX));
            }
            _ => {
                self.read(size, false, false, RAX, Self::at(RDX, 0));
                let again = self.c.len();
                self.get(true, RCX, rs);
                if op == 1 {
                    self.op(0, true, 0, 0xf7, 2, R(RCX), false);
                }
                self.alu(true, [0, AND, XOR, OR][op as usize], RCX, R(RAX));
                self.locked(size, 1, 0xb0, RCX); // cmpxchg
                let back = self.skip(NE);
                self.c[back - 1] = i8::try_from(again as i64 - back as i64).unwrap() as u8;
            }
        }
        self.put(rt, RAX);
        Some(())
    }

    fn exclusive(&mut self, w: u32) -> Option<()> {
        let size = 1 << (w >> 30);
        let (rs, rn, rt) = (bits(w, 20, 16), bits(w, 9, 5), w & 31);
        let load = bits(w, 22, 22) == 1;
        match (bits(w, 23, 23), bits(w, 21, 21)) {
            (1, 0) => {
                // LDAR, STLR
                self.address(rn, 0);
                self.aligned(size);
                self.translate(!load, size);
                self.transfer(size, false, rt, load, false, false, 0);
                if !load {
                    self.fence();
                }
            }
            (1, 1) if bits(w, 14, 10) == 31 => {
                // CAS
                self.address(rn, 0);
                self.aligned(size);
                self.translate(true, size);
                self.host_addr();
                self.get(true, RAX, rs);
                self.read(size, false, false, RAX, R(RAX));
                self.get(true, RCX, rt);
                self.locked(size, 1, 0xb0, RCX);
                self.put(rs, RAX);
            }
            (0, 0) if load => {
                // LDXR, LDAXR: what was read is what the store-exclusive expects to find.
                self.address(rn, 0);
                self.aligned(size);
                self.translate(false, size);
                self.mov_to(true, field(STATE.reserved), RAX);
                self.read(size, false, false, RDX, I(RAX, RCX, 1, 0));
                self.mov_to(true, field(STATE.reserved + 8), RDX);
                self.put(rt, RDX);
            }
            (0, 0) => {
                // STXR, STLXR
                self.address(rn, 0);
                self.aligned(size);
                self.translate(true, size);
                self.alu(true, CMP, RAX, field(STATE.reserved));
                let first = self.skip(NE);
                self.host_addr();
                self.mov(true, RAX, field(STATE.reserved + 8));
                self.get(true, RCX, rt);
                self.locked(size, 1, 0xb0, RCX);
                let second = self.skip(NE);
                self.mov_const(RCX, 0);
                let done = self.skip_always();
                self.land(first);
                self.land(second);
                self.mov_const(RCX, 1);
                self.land(done);
                // The monitor is closed: an address of all ones.
                self.mov_mem_imm(field(STATE.reserved), -1);
                self.put(rs, RCX);
            }
            _ => return None,
        }
        Some(())
    }

    // --- vectors ---

    /// xmm d = a op b for an integer operation of map 0F.
    fn vop(&mut self, opc: u8, d: u8, a: u8, b: u8) {
        self.vex(1, 1, false, opc, d, a, R(b));
    }
    fn vop38(&mut self, opc: u8, d: u8, a: u8, b: u8) {
        self.vex(1, 2, false, opc, d, a, R(b));
    }
    fn vload(&mut self, x: u8, from: Rm) {
        self.vex(2, 1, false, 0x6f, x, 0, from);
    }
    /// The whole register, or its low half with zeros above.
    fn vget(&mut self, x: u8, g: u32, q: bool) {
        if q {
            self.vload(x, M(vreg(g)));
        } else {
            self.vex(2, 1, false, 0x7e, x, 0, M(vreg(g)));
        }
    }
    fn vput(&mut self, g: u32, x: u8) {
        self.vex(2, 1, false, 0x7f, x, 0, M(vreg(g)));
    }
    /// Writes a result, whose upper half is zero unless q.
    fn vend(&mut self, g: u32, x: u8, q: bool) {
        if !q {
            self.vex(2, 1, false, 0x7e, x, 0, R(x));
        }
        self.vput(g, x);
    }
    /// Clobbers rax.
    fn vconst(&mut self, x: u8, lo: u64, hi: u64) {
        if lo == 0 && hi == 0 {
            self.vop(0xef, x, x, x);
            return;
        }
        self.mov_const(RAX, lo);
        self.vex(1, 1, true, 0x6e, x, 0, R(RAX));
        if hi == lo {
            self.vop(0x6c, x, x, x);
        } else if hi != 0 {
            self.mov_const(RAX, hi);
            self.vex(1, 3, true, 0x22, x, x, R(RAX));
            self.c.push(1);
        }
    }
    fn vones(&mut self, x: u8) {
        self.vop(0x76, x, x, x);
    }
    /// Shifts elements of 1 << size bytes, size 1 to 3; no ASR of size 3.
    fn vshift(&mut self, kind: u32, size: u32, d: u8, a: u8, by: u32) {
        let ext = match kind {
            LSR => 2,
            ASR => 4,
            _ => 6,
        };
        self.vex(1, 1, false, 0x70 + size as u8, ext, d, R(a));
        self.c.push(by as u8);
    }
    /// Whole-register byte shift right.
    fn vbytes_down(&mut self, d: u8, a: u8, by: u8) {
        self.vex(1, 1, false, 0x73, 3, d, R(a));
        self.c.push(by);
    }
    fn vshuffle(&mut self, d: u8, a: u8, how: [u8; 16], tmp: u8) {
        let v = u128::from_le_bytes(how);
        self.vconst(tmp, v as u64, (v >> 64) as u64);
        self.vop38(0x00, d, a, tmp);
    }
    /// xmm0 = the bytes `how` picks: 0-15 from xmm0, 16-31 from xmm1. Clobbers xmm2.
    fn vpick(&mut self, how: [u8; 16]) {
        self.vshuffle(0, 0, how.map(|i| if i < 16 { i } else { 0x80 }), 2);
        self.vshuffle(1, 1, how.map(|i| if i < 16 { 0x80 } else { i - 16 }), 2);
        self.vop(0xeb, 0, 0, 1);
    }

    /// Leaves if an element of xmm0 is a NaN: A64 and x86 differ in which one. Clobbers xmm3.
    fn no_nan(&mut self, double: bool, packed: bool) {
        if packed {
            self.vex(double as u8, 1, false, 0xc2, 3, 0, R(0));
            self.c.push(3);
            self.vex(double as u8, 1, false, 0x50, RAX, 0, R(3));
            self.op(0, false, 0, 0x85, RAX, R(RAX), false);
            self.give_up(NE);
        } else {
            self.vex(double as u8, 1, false, 0x2e, 0, 0, R(0));
            self.give_up(P);
        }
    }

    fn simd(&mut self, w: u32) -> Option<()> {
        if super::soft::knows(w) {
            self.helper(w);
            return Some(());
        }
        if bits(w, 28, 24) == 0b11110 && bits(w, 30, 29) == 0 && bits(w, 21, 21) == 1 {
            return self.fp(w);
        }
        if w >> 24 == 0x1f {
            return self.fp_muladd(w);
        }
        let (d, n, m) = (w & 31, bits(w, 9, 5), bits(w, 20, 16));
        let (q, u, size) = (bits(w, 30, 30) == 1, bits(w, 29, 29) == 1, bits(w, 23, 22));
        if w & 0xffff_cc00 == 0x4e28_4800 {
            // AESE, AESD, AESMC, AESIMC
            self.vget(0, n, true);
            self.vop(0xef, 1, 1, 1);
            match bits(w, 13, 12) {
                op @ (0 | 1) => {
                    self.vex(1, 1, false, 0xef, 0, 0, M(vreg(d)));
                    self.vop38(if op == 0 { 0xdd } else { 0xdf }, 0, 0, 1);
                }
                2 => {
                    self.vop38(0xdf, 0, 0, 1);
                    self.vop38(0xdc, 0, 0, 1);
                }
                _ => self.vop38(0xdb, 0, 0, 0),
            }
            self.vput(d, 0);
            return Some(());
        }
        // The scalar forms of a few vector instructions: one 64-bit element.
        let scalar = w >> 30 == 1 && bits(w, 28, 28) == 1;
        if w >> 31 == 1 || (bits(w, 28, 28) == 1 && !scalar) {
            return None;
        }
        let v = w & !(1 << 28 | 1 << 30);
        if scalar {
            let three = v & 0x9f20_0400 == 0x0e20_0400
                && size == 3
                && matches!(bits(w, 15, 11), 0b00110 | 0b00111 | 0b10000 | 0b10001);
            let shift = v & 0x9f80_0400 == 0x0f00_0400
                && w & 1 << 22 != 0
                && matches!(
                    (u, bits(w, 15, 11)),
                    (_, 0) | (_, 2) | (_, 0b01010) | (true, 0b01000)
                );
            if v & 0xffe0_fc00 == 0x0e00_0400 {
                // DUP (element)
                let log = m.trailing_zeros();
                if log > 3 {
                    return None;
                }
                let lane = (m >> (log + 1)) << log;
                self.read(1 << log, false, false, RDX, M(vreg(n) + lane as i32));
                self.vex(1, 1, true, 0x6e, 0, 0, R(RDX));
                self.vput(d, 0);
                return Some(());
            }
            if v & 0x9f20_d400 == 0x0e20_0400 && size < 2 && bits(w, 12, 12) == 0 {
                // SQADD, UQADD, SQSUB, UQSUB
                let from = |g| M(vreg(g));
                self.read(1 << size, false, false, RAX, from(n));
                self.read(1 << size, false, false, RCX, from(m));
                self.vex(1, 1, false, 0x6e, 0, 0, R(RAX));
                self.vex(1, 1, false, 0x6e, 1, 0, R(RCX));
                self.saturate(bits(w, 13, 13) == 1, u, size);
                self.vput(d, 0);
                return Some(());
            }
            if three {
                return self.three_same(w, d, n, m, false, u, 3);
            }
            if shift {
                return self.shift_imm(w, d, n, false, u);
            }
            return None;
        }
        if w & 0x9f20_0400 == 0x0e20_0400 {
            if size == 3 && !q && bits(w, 15, 11) != 0b00011 {
                return None;
            }
            return self.three_same(w, d, n, m, q, u, size);
        }
        if w & 0x9f3e_0c00 == 0x0e20_0800 {
            return self.two_misc(w, d, n, q, u, size);
        }
        if w & 0x9f3e_0c00 == 0x0e30_0800 {
            return self.across(w, d, n, q, u, size);
        }
        if w & 0x9f20_0c00 == 0x0e20_0000 {
            return self.three_different(w, d, n, m, q, u, size);
        }
        if w & 0x9fe0_8400 == 0x0e00_0400 {
            return self.copy(w, d, n, m, q, u);
        }
        if w & 0x9f80_0400 == 0x0f00_0400 {
            return if bits(w, 22, 19) != 0 {
                self.shift_imm(w, d, n, q, u)
            } else {
                self.modified_imm(w, d, q, u)
            };
        }
        if w & 0xbfe0_8400 == 0x2e00_0000 {
            // EXT
            let by = bits(w, 14, 11);
            if q {
                self.vget(0, n, true);
                self.vget(1, m, true);
                self.vex(1, 3, false, 0x0f, 0, 1, R(0));
                self.c.push(by as u8);
            } else {
                if by > 7 {
                    return None;
                }
                self.vget(0, n, false);
                self.vget(1, m, false);
                self.vop(0x6c, 0, 0, 1);
                self.vbytes_down(0, 0, by as u8);
            }
            self.vend(d, 0, q);
            return Some(());
        }
        if w & 0xbf20_8c00 == 0x0e00_0800 {
            return self.permute(w, d, n, m, q, size);
        }
        if w & 0xbfe0_fc00 == 0x0e00_0000 {
            // TBL with one register: indices past 15 give 0, which PSHUFB does from 0x80 on.
            self.vget(0, n, true);
            self.vget(1, m, true);
            self.vconst(2, 0x7070_7070_7070_7070, 0x7070_7070_7070_7070);
            self.vop(0xdc, 1, 1, 2); // paddusb
            self.vop38(0x00, 0, 0, 1);
            self.vend(d, 0, q);
            return Some(());
        }
        None
    }

    /// xmm d = -1 where a > b.
    fn greater(&mut self, unsigned: bool, size: u32, d: u8, a: u8, b: u8, tmp: u8) {
        if unsigned {
            let top = [
                0x8080_8080_8080_8080,
                0x8000_8000_8000_8000,
                0x8000_0000_8000_0000,
                1 << 63,
            ][size as usize];
            self.vconst(tmp, top, top);
            self.vop(0xef, a, a, tmp);
            self.vop(0xef, b, b, tmp);
        }
        if size == 3 {
            self.vop38(0x37, d, a, b);
        } else {
            self.vop(0x64 + size as u8, d, a, b);
        }
    }
    fn equal(&mut self, size: u32, d: u8, a: u8, b: u8) {
        if size == 3 {
            self.vop38(0x29, d, a, b);
        } else {
            self.vop(0x74 + size as u8, d, a, b);
        }
    }
    fn vadd(&mut self, sub: bool, size: u32, d: u8, a: u8, b: u8) {
        let opc = if sub {
            0xf8 + size as u8
        } else {
            [0xfc, 0xfd, 0xfe, 0xd4][size as usize]
        };
        self.vop(opc, d, a, b);
    }
    /// xmm0 = xmm0 +- xmm1, saturated; sets FPSR.QC if that changed anything. Size 0 or 1.
    fn saturate(&mut self, sub: bool, unsigned: bool, size: u32) {
        let opc = match (sub, unsigned) {
            (false, false) => 0xec,
            (false, true) => 0xdc,
            (true, false) => 0xe8,
            (true, true) => 0xd8,
        };
        self.vadd(sub, size, 2, 0, 1);
        self.vop(opc + size as u8, 0, 0, 1);
        self.equal(0, 2, 2, 0);
        self.vex(1, 1, false, 0xd7, RAX, 0, R(2)); // vpmovmskb
        self.alui(false, CMP, R(RAX), 0xffff);
        let exact = self.skip(E);
        self.op(0, false, 0, 0x81, OR, field(STATE.fpsr), false);
        self.imm32(1 << 27);
        self.land(exact);
    }
    /// The larger or smaller of a and b; size 0 to 2.
    fn minmax(&mut self, min: bool, unsigned: bool, size: u32, d: u8, a: u8, b: u8) {
        match (size, unsigned, min) {
            (0, true, false) => self.vop(0xde, d, a, b),
            (0, true, true) => self.vop(0xda, d, a, b),
            (1, false, false) => self.vop(0xee, d, a, b),
            (1, false, true) => self.vop(0xea, d, a, b),
            _ => {
                let opc = 0x38
                    + (!min as u8) * 4
                    + match (size, unsigned) {
                        (0, _) => 0,
                        (1, _) => 2,
                        (_, false) => 1,
                        _ => 3,
                    };
                self.vop38(opc, d, a, b);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn three_same(
        &mut self,
        w: u32,
        d: u32,
        n: u32,
        m: u32,
        q: bool,
        u: bool,
        size: u32,
    ) -> Option<()> {
        let op = bits(w, 15, 11);
        if op >= 0b11000 {
            return self.fp_vector(op, d, n, m, q, u, size);
        }
        self.vget(0, n, q);
        self.vget(1, m, q);
        match op {
            0b00001 | 0b00101 if size < 2 => self.saturate(op == 0b00101, u, size),
            0b00010 if u && size < 2 => self.vop([0xe0, 0xe3][size as usize], 0, 0, 1),
            0b00011 => match (u, size) {
                (false, 0) => self.vop(0xdb, 0, 0, 1),
                (false, 1) => self.vop(0xdf, 0, 1, 0),
                (false, 2) => self.vop(0xeb, 0, 0, 1),
                (false, _) => {
                    self.vones(2);
                    self.vop(0xef, 1, 1, 2);
                    self.vop(0xeb, 0, 0, 1);
                }
                (true, 0) => self.vop(0xef, 0, 0, 1),
                (true, op) => {
                    // BSL, BIT, BIF: (if ^ else) & mask ^ else
                    self.vget(2, d, q);
                    let (yes, no, mask) = match op {
                        1 => (0, 1, 2),
                        2 => (0, 2, 1),
                        _ => (2, 0, 1),
                    };
                    self.vop(0xef, 3, yes, no);
                    self.vop(0xdb, 3, 3, mask);
                    self.vop(0xef, 0, 3, no);
                }
            },
            0b00110 => self.greater(u, size, 0, 0, 1, 2),
            0b00111 => {
                self.greater(u, size, 0, 1, 0, 2);
                self.vones(2);
                self.vop(0xef, 0, 0, 2);
            }
            0b01100 | 0b01101 if size < 3 => self.minmax(op & 1 == 1, u, size, 0, 0, 1),
            0b10000 => self.vadd(u, size, 0, 0, 1),
            0b10001 if u => self.equal(size, 0, 0, 1),
            0b10001 => {
                self.vop(0xdb, 0, 0, 1);
                self.vop(0xef, 1, 1, 1);
                self.equal(size, 0, 0, 1);
                self.vones(1);
                self.vop(0xef, 0, 0, 1);
            }
            0b10010 | 0b10011 if size < 3 && !(op == 0b10011 && u) => {
                match size {
                    0 => {
                        // Odd and even bytes apart, as words.
                        self.vshift(LSR, 1, 2, 0, 8);
                        self.vshift(LSR, 1, 3, 1, 8);
                        self.vop(0xd5, 2, 2, 3);
                        self.vshift(LSL, 1, 2, 2, 8);
                        self.vop(0xd5, 0, 0, 1);
                        self.vshift(LSL, 1, 0, 0, 8);
                        self.vshift(LSR, 1, 0, 0, 8);
                        self.vop(0xeb, 0, 0, 2);
                    }
                    1 => self.vop(0xd5, 0, 0, 1),
                    _ => self.vop38(0x40, 0, 0, 1),
                }
                if op == 0b10010 {
                    self.vget(1, d, q);
                    self.vadd(u, size, 0, 1, 0);
                }
            }
            0b10100 | 0b10101 | 0b10111 => {
                if (op == 0b10111 && u) || (op != 0b10111 && size == 3) {
                    return None;
                }
                // Even elements to xmm0, odd ones to xmm1.
                let es = 1usize << size;
                if !q {
                    self.vop(0x6c, 0, 0, 1);
                    self.vop(0xef, 1, 1, 1);
                }
                self.vload(3, R(1));
                self.vload(1, R(0));
                self.vload(2, R(3));
                let half = |odd: usize| -> [u8; 16] {
                    std::array::from_fn(|i| {
                        if i < 8 {
                            ((i / es * 2 + odd) * es + i % es) as u8
                        } else {
                            0x80
                        }
                    })
                };
                // xmm0 and xmm1 are n, xmm2 and xmm3 are m.
                for (odd, n, m) in [(0, 0, 2), (1, 1, 3)] {
                    let v = u128::from_le_bytes(half(odd));
                    self.mov_const(RAX, v as u64);
                    // No vector register is left for the mask: `enter_code` leaves room on the stack.
                    self.mov_to(true, I(4, 4, 1, 0), RAX);
                    self.mov_const(RAX, (v >> 64) as u64);
                    self.mov_to(true, I(4, 4, 1, 8), RAX);
                    self.vex(1, 2, false, 0x00, n, n, I(4, 4, 1, 0));
                    self.vex(1, 2, false, 0x00, m, m, I(4, 4, 1, 0));
                    self.vop(0x6c, n, n, m);
                }
                if op == 0b10111 {
                    self.vadd(false, size, 0, 0, 1);
                } else {
                    self.minmax(op & 1 == 1, u, size, 0, 0, 1);
                }
            }
            _ => return None,
        }
        self.vend(d, 0, q);
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn fp_vector(
        &mut self,
        op: u32,
        d: u32,
        n: u32,
        m: u32,
        q: bool,
        u: bool,
        size: u32,
    ) -> Option<()> {
        let (alt, double) = (size >> 1 == 1, size & 1 == 1);
        if double && !q {
            return None;
        }
        let pp = double as u8;
        let opc = match (u, op, alt) {
            (false, 0b11010, false) => 0x58,
            (false, 0b11010, true) => 0x5c,
            (true, 0b11011, false) => 0x59,
            (true, 0b11111, false) if q => 0x5e, // else 0/0 above the low half
            (false, 0b11001, _) => 0,
            _ => return None,
        };
        self.vget(1, n, q);
        self.vget(2, m, q);
        if opc == 0 {
            self.vget(0, d, q);
            self.vex(1, 2, double, if alt { 0xbc } else { 0xb8 }, 0, 1, R(2));
        } else {
            self.vex(pp, 1, false, opc, 0, 1, R(2));
        }
        self.no_nan(double, true);
        self.vend(d, 0, q);
        Some(())
    }

    fn two_misc(&mut self, w: u32, d: u32, n: u32, q: bool, u: bool, size: u32) -> Option<()> {
        let op = bits(w, 16, 12);
        if size == 3 && !q {
            return None;
        }
        let zero = |a: &mut Self| a.vop(0xef, 1, 1, 1);
        self.vget(0, n, q);
        match (u, op) {
            (_, 0b00000 | 0b00001) => {
                // REV: reverse elements in groups.
                let group = match (u, op) {
                    (false, 0) => 8,
                    (true, 0) => 4,
                    (false, _) => 2,
                    _ => return None,
                };
                let es = 1 << size;
                if es >= group {
                    return None;
                }
                let how = std::array::from_fn(|i| {
                    let (g, e, b) = (i / group, i % group / es, i % es);
                    (g * group + (group / es - 1 - e) * es + b) as u8
                });
                self.vshuffle(0, 0, how, 1);
            }
            (_, 0b00010) if size < 3 => {
                // SADDLP, UADDLP
                if size == 2 {
                    if u {
                        self.vshift(LSR, 3, 1, 0, 32);
                        self.vshift(LSL, 3, 0, 0, 32);
                        self.vshift(LSR, 3, 0, 0, 32);
                        self.vadd(false, 3, 0, 0, 1);
                    } else {
                        return None;
                    }
                } else {
                    let half = 8 << size;
                    let down = if u { LSR } else { ASR };
                    self.vshift(down, size + 1, 1, 0, half);
                    self.vshift(LSL, size + 1, 0, 0, half);
                    self.vshift(down, size + 1, 0, 0, half);
                    self.vadd(false, size + 1, 0, 0, 1);
                }
            }
            (false, 0b00101) if size == 0 => {
                // CNT, a nibble at a time
                self.vconst(1, 0x0f0f_0f0f_0f0f_0f0f, 0x0f0f_0f0f_0f0f_0f0f);
                self.vconst(2, 0x0302_0201_0201_0100, 0x0403_0302_0302_0201);
                self.vshift(LSR, 1, 3, 0, 4);
                self.vop(0xdb, 0, 0, 1);
                self.vop(0xdb, 3, 3, 1);
                self.vop38(0x00, 0, 2, 0);
                self.vop38(0x00, 3, 2, 3);
                self.vop(0xfc, 0, 0, 3);
            }
            (true, 0b00101) if size == 0 => {
                self.vones(1);
                self.vop(0xef, 0, 0, 1);
            }
            (_, 0b01000..=0b01010) => {
                if op == 0b01010 && u {
                    return None;
                }
                zero(self);
                match (u, op) {
                    (false, 0b01000) => self.greater(false, size, 0, 0, 1, 2),
                    (false, 0b01001) => self.equal(size, 0, 0, 1),
                    (_, 0b01010) => self.greater(false, size, 0, 1, 0, 2),
                    (_, op) => {
                        // CMGE = !(0 > n), CMLE = !(n > 0)
                        if op == 0b01000 {
                            self.greater(false, size, 0, 1, 0, 2);
                        } else {
                            self.greater(false, size, 0, 0, 1, 2);
                        }
                        self.vones(1);
                        self.vop(0xef, 0, 0, 1);
                    }
                }
            }
            (true, 0b01011) => {
                zero(self);
                self.vadd(true, size, 0, 1, 0);
            }
            (false, 0b01011) if size < 3 => self.vex(1, 2, false, 0x1c + size as u8, 0, 0, R(0)),
            (false, 0b10010) if size < 3 => {
                // XTN, XTN2
                self.vget(0, n, true);
                self.narrow(d, size, q);
                return Some(());
            }
            (_, 0b01111) if size >= 2 => {
                let double = size == 3;
                let top = if double {
                    1 << 63
                } else {
                    0x8000_0000_8000_0000
                };
                let mask = if u { top } else { !top };
                self.vconst(1, mask, mask);
                self.vop(if u { 0xef } else { 0xdb }, 0, 0, 1);
            }
            (false, 0b11101) if size == 0 => self.vex(0, 1, false, 0x5b, 0, 0, R(0)), // SCVTF
            _ => return None,
        }
        self.vend(d, 0, q);
        Some(())
    }

    /// The low halves of the 2 << size byte elements of xmm0 to the low or (upper) high half of d.
    fn narrow(&mut self, d: u32, size: u32, upper: bool) {
        let es = 1usize << size;
        let how = std::array::from_fn(|i| {
            if i < 8 {
                (i / es * 2 * es + i % es) as u8
            } else {
                0x80
            }
        });
        self.vshuffle(0, 0, how, 1);
        if upper {
            self.vget(1, d, false);
            self.vop(0x6c, 0, 1, 0);
        }
        self.vput(d, 0);
    }

    fn across(&mut self, w: u32, d: u32, n: u32, q: bool, u: bool, size: u32) -> Option<()> {
        let op = bits(w, 16, 12);
        if size > 2 || (size == 2 && !q) {
            return None;
        }
        self.vget(0, n, q);
        let bits_out = match (u, op) {
            (_, 0b11011 | 0b00011) if size == 0 => {
                if op == 0b11011 && u || op == 0b00011 && !u {
                    return None;
                }
                self.vop(0xef, 1, 1, 1);
                self.vop(0xf6, 0, 0, 1); // psadbw
                self.vbytes_down(1, 0, 8);
                self.vop(0xfe, 0, 0, 1);
                if op == 0b11011 { 8 } else { 16 }
            }
            (false, 0b11011) | (_, 0b01010 | 0b11010) => {
                let mut by = if q { 8 } else { 4 };
                while by >= 1 << size {
                    self.vbytes_down(1, 0, by);
                    if op == 0b11011 {
                        self.vadd(false, size, 0, 0, 1);
                    } else {
                        self.minmax(op == 0b11010, u, size, 0, 0, 1);
                    }
                    by /= 2;
                }
                8 << size
            }
            _ => return None,
        };
        self.vex(1, 1, false, 0x7e, 0, 0, R(RAX));
        if bits_out < 32 {
            self.read(bits_out / 8, false, false, RAX, R(RAX));
        }
        self.vex(1, 1, false, 0x6e, 0, 0, R(RAX));
        self.vput(d, 0);
        Some(())
    }

    /// xmm x = elements of the low half of g, or the upper one, widened.
    fn widen(&mut self, x: u8, g: u32, upper: bool, unsigned: bool, size: u32) {
        let opc = [0x20, 0x23, 0x25][size as usize] + if unsigned { 0x10 } else { 0 };
        self.vex(
            1,
            2,
            false,
            opc,
            x,
            0,
            M(vreg(g) + if upper { 8 } else { 0 }),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn three_different(
        &mut self,
        w: u32,
        d: u32,
        n: u32,
        m: u32,
        q: bool,
        u: bool,
        size: u32,
    ) -> Option<()> {
        let op = bits(w, 15, 12);
        if op == 0b1110 && !u && size == 3 {
            // PMULL
            self.vget(0, n, true);
            self.vget(1, m, true);
            self.vex(1, 3, false, 0x44, 0, 0, R(1));
            self.c.push(if q { 0x11 } else { 0 });
            self.vput(d, 0);
            return Some(());
        }
        if size == 3 {
            return None;
        }
        match op {
            0b0000..=0b0011 => {
                if op & 1 == 0 {
                    self.widen(0, n, q, u, size);
                } else {
                    self.vget(0, n, true);
                }
                self.widen(1, m, q, u, size);
                self.vadd(op & 2 != 0, size + 1, 0, 0, 1);
            }
            0b1000 | 0b1010 | 0b1100 => {
                self.widen(0, n, q, u, size);
                self.widen(1, m, q, u, size);
                match size {
                    0 => self.vop(0xd5, 0, 0, 1),
                    1 => self.vop38(0x40, 0, 0, 1),
                    _ if u => self.vop(0xf4, 0, 0, 1),
                    _ => self.vop38(0x28, 0, 0, 1),
                }
                if op != 0b1100 {
                    self.vget(1, d, true);
                    self.vadd(op == 0b1010, size + 1, 0, 1, 0);
                }
            }
            _ => return None,
        }
        self.vput(d, 0);
        Some(())
    }

    fn copy(&mut self, w: u32, d: u32, n: u32, imm5: u32, q: bool, op: bool) -> Option<()> {
        let log = imm5.trailing_zeros();
        if log > 3 {
            return None;
        }
        let size = 1 << log;
        let lane = ((imm5 >> (log + 1)) << log) as i32;
        let imm4 = bits(w, 14, 11);
        let broadcast = [0x78, 0x79, 0x58, 0x59][log as usize];
        if op {
            // INS (element)
            if !q || imm4 & (size - 1) != 0 {
                return None;
            }
            self.read(size, false, false, RDX, M(vreg(n) + imm4 as i32));
            self.write(size, M(vreg(d) + lane), RDX);
            return Some(());
        }
        match imm4 {
            0b0000 | 0b0001 => {
                if log == 3 && !q {
                    return None;
                }
                if imm4 == 0 {
                    self.vex(1, 2, false, broadcast, 0, 0, M(vreg(n) + lane));
                } else {
                    self.get(true, RDX, n);
                    self.vex(1, 1, true, 0x6e, 0, 0, R(RDX));
                    self.vex(1, 2, false, broadcast, 0, 0, R(0));
                }
                self.vend(d, 0, q);
            }
            0b0011 if q => {
                self.get(true, RDX, n);
                self.write(size, M(vreg(d) + lane), RDX);
            }
            0b0101 if log < 2 || (log == 2 && q) => {
                self.read(size, true, q, RDX, M(vreg(n) + lane));
                self.put(d, RDX);
            }
            0b0111 if (log == 3) == q => {
                self.read(size, false, false, RDX, M(vreg(n) + lane));
                self.put(d, RDX);
            }
            _ => return None,
        }
        Some(())
    }

    fn shift_imm(&mut self, w: u32, d: u32, n: u32, q: bool, u: bool) -> Option<()> {
        let op = bits(w, 15, 11);
        let imm = bits(w, 22, 16);
        let size = 31 - 3 - (imm.leading_zeros());
        let esize = 8 << size;
        let scalar = bits(w, 28, 28) == 1;
        if size == 3 && !q && !scalar {
            return None;
        }
        let (right, left) = (2 * esize - imm, imm - esize);
        // The bits a byte shift may keep.
        let bytes = |b: u32| (b as u64 & 0xff) * 0x0101_0101_0101_0101;
        // xmm0 >>= right or <<= left, logical
        let logical = |a: &mut Self, kind: u32, by: u32| {
            if size > 0 {
                a.vshift(kind, size, 0, 0, by);
            } else {
                a.vshift(kind, 1, 0, 0, by);
                let mask = bytes(if kind == LSR { 0xff >> by } else { 0xff << by });
                a.vconst(1, mask, mask);
                a.vop(0xdb, 0, 0, 1);
            }
        };
        match (u, op) {
            (_, 0b00000 | 0b00010) => {
                self.vget(0, n, q);
                if u {
                    logical(self, LSR, right);
                } else {
                    let right = right.min(esize - 1);
                    if size == 1 || size == 2 {
                        self.vshift(ASR, size, 0, 0, right);
                    } else {
                        // (x >>> n ^ s) - s, with s where the sign bit went
                        logical(self, LSR, right);
                        let s = 1u64 << (esize - 1 - right);
                        let s = if size == 0 { bytes(s as u32) } else { s };
                        self.vconst(1, s, s);
                        self.vop(0xef, 0, 0, 1);
                        self.vadd(true, size, 0, 0, 1);
                    }
                }
                if op == 0b00010 {
                    self.vget(1, d, q);
                    self.vadd(false, size, 0, 0, 1);
                }
            }
            (false, 0b01010) => {
                self.vget(0, n, q);
                logical(self, LSL, left);
            }
            (true, 0b01000 | 0b01010) => {
                // SRI, SLI: what the shift leaves empty stays d's.
                let ones = if esize == 64 { !0 } else { (1u64 << esize) - 1 };
                let keep = if op == 0b01010 {
                    ones & !(ones << left)
                } else if right == 64 {
                    ones
                } else {
                    ones & !(ones >> right)
                };
                let mut keep = keep;
                let mut width = esize;
                while width < 64 {
                    keep |= keep << width;
                    width *= 2;
                }
                self.vget(0, n, q);
                if op == 0b01010 {
                    logical(self, LSL, left);
                } else {
                    logical(self, LSR, right);
                }
                self.vconst(1, keep, keep);
                self.vget(2, d, q);
                self.vop(0xdb, 2, 2, 1);
                self.vop(0xeb, 0, 0, 2);
            }
            (false, 0b10000) if size < 3 => {
                // SHRN: right counts from the wide element's 2 * esize.
                self.vget(0, n, true);
                self.vshift(LSR, size + 1, 0, 0, right);
                self.narrow(d, size, q);
                return Some(());
            }
            (_, 0b10100) if size < 3 => {
                self.widen(0, n, q, u, size);
                if left > 0 {
                    self.vshift(LSL, size + 1, 0, 0, left);
                }
                self.vput(d, 0);
                return Some(());
            }
            _ => return None,
        }
        self.vend(d, 0, q);
        Some(())
    }

    fn modified_imm(&mut self, w: u32, d: u32, q: bool, op: bool) -> Option<()> {
        if bits(w, 11, 11) == 1 {
            return None;
        }
        let imm = (bits(w, 18, 16) << 5 | bits(w, 9, 5)) as u64;
        let cmode = bits(w, 15, 12);
        let v = match cmode {
            0..=7 => (imm << (8 * (cmode >> 1))) * 0x1_0000_0001,
            8..=11 => (imm << (8 * (cmode >> 1 & 1))) * 0x0001_0001_0001_0001,
            12 => (imm << 8 | 0xff) * 0x1_0000_0001,
            13 => (imm << 16 | 0xffff) * 0x1_0000_0001,
            14 if !op => imm * 0x0101_0101_0101_0101,
            14 => (0..8).fold(0, |v, i| v | ((imm >> i & 1) * (0xff << (8 * i)))),
            _ if !op => fp_imm(imm as u32, false) * 0x1_0000_0001,
            _ if q => fp_imm(imm as u32, true),
            _ => return None,
        };
        if cmode < 12 && cmode & 1 == 1 {
            // ORR, BIC
            self.vget(0, d, q);
            self.vconst(1, v, v);
            if op {
                self.vop(0xdf, 0, 1, 0);
            } else {
                self.vop(0xeb, 0, 0, 1);
            }
        } else {
            let v = if op && cmode < 14 { !v } else { v };
            self.vconst(0, v, v);
        }
        self.vend(d, 0, q);
        Some(())
    }

    fn permute(&mut self, w: u32, d: u32, n: u32, m: u32, q: bool, size: u32) -> Option<()> {
        if size == 3 && !q {
            return None;
        }
        let es = 1usize << size;
        let count = (if q { 16 } else { 8 }) / es;
        let op = bits(w, 14, 12);
        let part = (op >> 2) as usize;
        self.vget(0, n, q);
        self.vget(1, m, q);
        if op & 3 == 3 && (q || part == 0) {
            let opc = [0x60, 0x61, 0x62, 0x6c, 0x68, 0x69, 0x6a, 0x6d][part * 4 + size as usize];
            self.vop(opc, 0, 0, 1);
        } else {
            let element = |i: usize| match op & 3 {
                1 => 2 * i + part,
                2 => (i & !1) + part + (i & 1) * count,
                3 => count / 2 * part + i / 2 + (i & 1) * count,
                _ => usize::MAX,
            };
            if op & 3 == 0 {
                return None;
            }
            let how = std::array::from_fn(|b| {
                let i = b / es;
                if i >= count {
                    return b as u8;
                }
                let e = element(i);
                let from = if e >= count { 16 } else { 0 };
                (from + e % count * es + b % es) as u8
            });
            self.vpick(how);
        }
        self.vend(d, 0, q);
        Some(())
    }

    // --- scalar floating point ---

    fn fget(&mut self, x: u8, g: u32, double: bool) {
        self.vex(if double { 3 } else { 2 }, 1, false, 0x10, x, 0, M(vreg(g)));
    }
    /// v = the low 4 or 8 bytes of rax, zeros above.
    fn fput_rax(&mut self, g: u32, double: bool) {
        self.vex(1, 1, double, 0x6e, 0, 0, R(RAX));
        self.vput(g, 0);
    }

    fn fp(&mut self, w: u32) -> Option<()> {
        let (d, n, m) = (w & 31, bits(w, 9, 5), bits(w, 20, 16));
        let double = match bits(w, 23, 22) {
            0 => false,
            1 => true,
            2 if w & 0xfffe_fc00 == 0x9eae_0000 => {
                // FMOV to or from the upper half
                if m & 1 == 0 {
                    self.mov(true, RAX, M(vreg(n) + 8));
                    self.put(d, RAX);
                } else {
                    self.get(true, RAX, n);
                    self.mov_to(true, M(vreg(d) + 8), RAX);
                }
                return Some(());
            }
            _ => return None,
        };
        let pp = if double { 3 } else { 2 };
        if bits(w, 15, 10) == 0 {
            return self.fp_int(w, d, n, double);
        }
        if w >> 31 == 1 {
            return None;
        }
        match bits(w, 11, 10) {
            2 => {
                let op = bits(w, 15, 12);
                self.fget(0, n, double);
                self.fget(1, m, double);
                let opc = match op {
                    0 | 8 => 0x59,
                    1 => 0x5e,
                    2 => 0x58,
                    3 => 0x5c,
                    4..=7 => {
                        // Equal: zeros may differ in sign. Unordered: NaNs.
                        self.vex(double as u8, 1, false, 0x2e, 0, 0, R(1));
                        self.give_up(E);
                        if op & 1 == 0 { 0x5f } else { 0x5d }
                    }
                    _ => return None,
                };
                self.vex(pp, 1, false, opc, 0, 0, R(1));
                if op < 4 || op == 8 {
                    self.no_nan(double, false);
                }
                if op == 8 {
                    self.vconst(1, if double { 1 << 63 } else { 1 << 31 }, 0);
                    self.vop(0xef, 0, 0, 1);
                }
                self.vput(d, 0);
            }
            3 => {
                // FCSEL
                self.mov(double, RCX, M(vreg(m)));
                self.mov(double, RDX, M(vreg(n)));
                let c = bits(w, 15, 12);
                if c < 14 {
                    let cc = self.cond(c);
                    self.cmov(true, cc, RCX, R(RDX));
                } else {
                    self.mov(true, RCX, R(RDX));
                }
                self.vex(1, 1, true, 0x6e, 0, 0, R(RCX));
                self.vput(d, 0);
            }
            0 if bits(w, 15, 10) == 0b001000 && w & 7 == 0 => {
                // FCMP, FCMPE
                self.fget(0, n, double);
                if w & 8 != 0 {
                    if m != 0 {
                        return None;
                    }
                    self.vop(0xef, 1, 1, 1);
                } else {
                    self.fget(1, m, double);
                }
                let opc = if w & 16 != 0 { 0x2f } else { 0x2e };
                self.vex(double as u8, 1, false, opc, 0, 0, R(1));
                self.mov_const(RAX, F_C as u64);
                for (cc, f) in [(E, F_Z | F_C), (B, F_N), (P, F_C | 1)] {
                    self.mov_const(RCX, f as u64);
                    self.cmov(false, cc, RAX, R(RCX));
                }
                self.mov_to(false, field(STATE.nzcv), RAX);
            }
            0 if bits(w, 12, 10) == 0b100 && n == 0 => {
                self.vconst(0, fp_imm(bits(w, 20, 13), double), 0);
                self.vput(d, 0);
            }
            0 if bits(w, 14, 10) == 0b10000 => {
                let op = bits(w, 20, 15);
                match op {
                    0..=2 => {
                        self.mov(double, RAX, M(vreg(n)));
                        if op > 0 {
                            // btr, btc
                            let ext = if op == 1 { 6 } else { 7 };
                            self.op(0, double, 1, 0xba, ext, R(RAX), false);
                            self.c.push(if double { 63 } else { 31 });
                        }
                        self.fput_rax(d, double);
                    }
                    3 => {
                        self.fget(0, n, double);
                        self.vex(pp, 1, false, 0x51, 0, 0, R(0));
                        self.no_nan(double, false);
                        self.vput(d, 0);
                    }
                    4 | 5 if (op == 5) != double => {
                        self.fget(0, n, double);
                        self.vex(pp, 1, false, 0x5a, 0, 0, R(0));
                        self.no_nan(!double, false);
                        // The upper part of the destination may hold the source's.
                        self.vex(1, 1, !double, 0x7e, 0, 0, R(RAX));
                        self.fput_rax(d, !double);
                    }
                    8..=11 | 14 | 15 => {
                        self.fget(0, n, double);
                        let mode = match op {
                            8..=11 => [8, 10, 9, 11][op as usize - 8],
                            14 => 4,
                            _ => 12,
                        };
                        self.vex(1, 3, false, 0x0a + double as u8, 0, 0, R(0));
                        self.c.push(mode);
                        self.no_nan(double, false);
                        self.vput(d, 0);
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn fp_int(&mut self, w: u32, d: u32, n: u32, double: bool) -> Option<()> {
        let sf = w >> 31 == 1;
        let (rmode, op) = (bits(w, 20, 19), bits(w, 18, 16));
        let pp = if double { 3 } else { 2 };
        match (rmode, op) {
            (0, 6) if sf == double => {
                self.mov(sf, RAX, M(vreg(n)));
                self.put(d, RAX);
            }
            (0, 7) if sf == double => {
                self.get(sf, RAX, n);
                self.fput_rax(d, double);
            }
            (0, 2 | 3) => {
                // SCVTF, UCVTF
                let unsigned = op == 3;
                self.get(sf, RAX, n);
                if unsigned && sf {
                    self.op(0, true, 0, 0x85, RAX, R(RAX), false);
                    self.give_up(S);
                }
                self.vop(0xef, 0, 0, 0);
                self.vex(pp, 1, sf || unsigned, 0x2a, 0, 0, R(RAX));
                self.vput(d, 0);
            }
            (_, 0 | 1) => {
                // FCVTNS to FCVTZU
                self.fget(0, n, double);
                if rmode < 3 {
                    self.vex(1, 3, false, 0x0a + double as u8, 0, 0, R(0));
                    self.c.push([0, 2, 1][rmode as usize]);
                }
                let unsigned = op == 1;
                let wide = sf || unsigned;
                self.vex(pp, 1, wide, 0x2c, RAX, 0, R(0));
                // What is out of range gives the most negative number.
                if unsigned {
                    if sf {
                        self.op(0, true, 0, 0x85, RAX, R(RAX), false);
                        self.give_up(S);
                    } else {
                        self.mov(true, RCX, R(RAX));
                        self.shift(true, LSR, R(RCX), 32);
                        self.give_up(NE);
                    }
                } else {
                    self.alui(sf, CMP, R(RAX), 1); // overflows only there
                    self.give_up(O);
                }
                self.put(d, RAX);
            }
            _ => return None,
        }
        Some(())
    }

    fn fp_muladd(&mut self, w: u32) -> Option<()> {
        let double = match bits(w, 23, 22) {
            0 => false,
            1 => true,
            _ => return None,
        };
        self.fget(0, bits(w, 14, 10), double);
        self.fget(1, bits(w, 9, 5), double);
        self.fget(2, bits(w, 20, 16), double);
        // FMADD, FMSUB, FNMADD, FNMSUB
        let opc = [0xb9, 0xbd, 0xbf, 0xbb][(bits(w, 21, 21) << 1 | bits(w, 15, 15)) as usize];
        self.vex(1, 2, double, opc, 0, 1, R(2));
        self.no_nan(double, false);
        self.vput(w & 31, 0);
        Some(())
    }
}

/// The value of an 8-bit floating-point immediate.
fn fp_imm(imm: u32, double: bool) -> u64 {
    let (sign, b, low) = ((imm >> 7) as u64, (imm >> 6 & 1) as u64, (imm & 63) as u64);
    if double {
        sign << 63 | (b ^ 1) << 62 | (b * 0xff) << 54 | low << 48
    } else {
        sign << 31 | (b ^ 1) << 30 | (b * 0x1f) << 25 | low << 19
    }
}

/// Translates the code at pc, counted from the start of the given page. `only` is the
/// address of that if the code need not run at others. None: the emulator runs the first
/// instruction. `site_base` is the number the block's first site gets.
pub fn translate(
    pc: u64,
    only: Option<u64>,
    page: &[u32; 1024],
    site_base: usize,
) -> Option<Block> {
    let code = &page[pc as usize >> 2..];
    let mut n = code.len().min(MAX_BLOCK);
    let asm = |pc: u64, n: usize| Asm {
        c: Vec::with_capacity(2048),
        sites: Vec::new(),
        site_base,
        cold: Vec::new(),
        pc,
        only,
        n: n as u32,
        k: 0,
        page,
        fl: Fl::State,
        saved: true,
        known: [None; 32],
    };
    // Charging and side exits need the length first: try, and shorten to what was taken.
    loop {
        let mut a = asm(pc, n);
        a.alui(true, SUB, R(LEFT), n as i32);
        let budget = a.site(Kind::Budget, pc, n as u32, 0);
        a.jcc_cold(S, Cold::Site(budget));
        let mut taken = 0;
        let mut ended = false;
        let mut unknown = false;
        for (k, &w) in code[..n].iter().enumerate() {
            a.k = k as u32;
            match a.insn(w) {
                Some(end) => {
                    taken = k + 1;
                    if end {
                        ended = true;
                        break;
                    }
                }
                None => {
                    unknown = true;
                    break;
                }
            }
        }
        if taken == 0 {
            return None;
        }
        if taken < n {
            n = taken;
            continue;
        }
        if !ended {
            a.k = n as u32 - 1;
            let next = pc + 4 * n as u64;
            a.spill(next);
            // Go straight to the emulator if it has to run what follows.
            unknown |= code.get(n).is_some_and(|&w| asm(next, 1).insn(w).is_none());
            if unknown {
                let s = a.site(Kind::Fallback, next, 0, 0);
                a.leave(s);
            } else {
                a.jump(next);
            }
        }
        return Some(a.finish());
    }
}

pub mod arena {
    use super::{BIAS, State};
    use std::mem::offset_of;

    const SIZE: usize = 120 << 20;

    const fn off(o: usize) -> i32 {
        o as i32 - BIAS
    }

    /// Loads the guest's registers and jumps to code; comes back through `exit`. rax carries the
    /// address of a load or store both ways.
    #[unsafe(naked)]
    unsafe extern "sysv64" fn enter_code(st: *mut State, code: usize) {
        core::arch::naked_asm!(
            "push rbx",
            "push rbp",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            "sub rsp, 40",
            "lea rbp, [rdi + {bias}]",
            "mov rcx, rsi",
            "stmxcsr [rbp + {host}]",
            "ldmxcsr [rbp + {guest}]",
            "mov rax, [rbp + {ea}]",
            "mov rbx, [rbp - {bias}]",
            "mov rsi, [rbp - {bias} + 8]",
            "mov rdi, [rbp - {bias} + 16]",
            "mov r8, [rbp - {bias} + 24]",
            "mov r9, [rbp - {bias} + 32]",
            "mov r10, [rbp - {bias} + 40]",
            "mov r11, [rbp - {bias} + 48]",
            "mov r12, [rbp + {left}]",
            "mov r13, [rbp - {bias} + 152]",
            "mov r14, [rbp - {bias} + 160]",
            "mov r15, [rbp - {bias} + 248]",
            "jmp rcx",
            bias = const BIAS,
            host = const off(offset_of!(State, mxcsr)) + 4,
            guest = const off(offset_of!(State, mxcsr)),
            ea = const off(offset_of!(State, ea)),
            left = const off(offset_of!(State, counter)),
        )
    }

    #[unsafe(naked)]
    unsafe extern "sysv64" fn exit() {
        core::arch::naked_asm!(
            "mov [rbp + {ea}], rax",
            "mov [rbp - {bias}], rbx",
            "mov [rbp - {bias} + 8], rsi",
            "mov [rbp - {bias} + 16], rdi",
            "mov [rbp - {bias} + 24], r8",
            "mov [rbp - {bias} + 32], r9",
            "mov [rbp - {bias} + 40], r10",
            "mov [rbp - {bias} + 48], r11",
            "mov [rbp + {left}], r12",
            "mov [rbp - {bias} + 152], r13",
            "mov [rbp - {bias} + 160], r14",
            "mov [rbp - {bias} + 248], r15",
            "stmxcsr [rbp + {guest}]",
            "ldmxcsr [rbp + {host}]",
            "add rsp, 40",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            "ret",
            bias = const BIAS,
            host = const off(offset_of!(State, mxcsr)) + 4,
            guest = const off(offset_of!(State, mxcsr)),
            ea = const off(offset_of!(State, ea)),
            left = const off(offset_of!(State, counter)),
        )
    }

    pub unsafe fn enter(st: *mut State, code: usize) {
        unsafe { enter_code(st, code) }
    }
    // MXCSR has what FPSR would.
    pub fn fpsr_in(_: &State) {}
    pub fn fpsr_out(_: &mut State) {}
    pub fn exit_address() -> usize {
        exit as *const () as usize
    }
    pub fn writable(_: bool) {}

    #[cfg(unix)]
    unsafe fn map() -> *mut u8 {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SIZE,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            std::ptr::null_mut()
        } else {
            p.cast()
        }
    }
    #[cfg(unix)]
    unsafe fn unmap(p: *mut u8) {
        unsafe { libc::munmap(p.cast(), SIZE) };
    }

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(at: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        fn VirtualFree(at: *mut u8, size: usize, kind: u32) -> i32;
    }
    #[cfg(windows)]
    unsafe fn map() -> *mut u8 {
        // MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE
        unsafe { VirtualAlloc(std::ptr::null_mut(), SIZE, 0x3000, 0x40) }
    }
    #[cfg(windows)]
    unsafe fn unmap(p: *mut u8) {
        unsafe { VirtualFree(p, 0, 0x8000) }; // MEM_RELEASE
    }

    pub struct Arena {
        base: *mut u8,
        pub used: usize,
    }

    /// Whether the host has the instructions `translate` relies on.
    pub fn supported() -> bool {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("fma")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("lzcnt")
            && is_x86_feature_detected!("sse4.2")
            && is_x86_feature_detected!("aes")
            && is_x86_feature_detected!("pclmulqdq")
    }

    impl Arena {
        pub fn new() -> Option<Self> {
            if !supported() {
                return None;
            }
            let base = unsafe { map() };
            (!base.is_null()).then_some(Self { base, used: 0 })
        }

        pub fn fits(&self, len: usize) -> bool {
            self.used + len + 16 <= SIZE
        }

        pub fn place(&mut self, code: &[u8]) -> usize {
            assert!(self.fits(code.len()));
            let at = unsafe { self.base.add(self.used) };
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len()) };
            self.used = (self.used + code.len()).next_multiple_of(16);
            at as usize
        }

        /// Makes the code at `at` jump to target. Only the vCPU that owns the arena runs it.
        pub fn patch_branch(&mut self, at: usize, target: usize) {
            let inside =
                |a: usize| (self.base as usize..self.base as usize + self.used).contains(&a);
            assert!(inside(at) && inside(at + 4) && inside(target));
            let d = (target as i64 - (at as i64 + 5)) as i32;
            let mut jump = [0xe9, 0, 0, 0, 0];
            jump[1..].copy_from_slice(&d.to_le_bytes());
            unsafe { std::ptr::copy_nonoverlapping(jump.as_ptr(), at as *mut u8, 5) };
        }
    }

    impl Drop for Arena {
        fn drop(&mut self) {
            unsafe { unmap(self.base) };
        }
    }
}

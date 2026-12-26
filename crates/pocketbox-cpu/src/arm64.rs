//! Translates blocks of A64 user code into A64 host code.
//!
//! Guest registers live in the host registers of the same number, except those in `spilled`,
//! which live in `State::x`. Host x25 is the `State`, x26 the instructions left, x27 the guest's
//! SP, x28 the software TLB, and x16, x17, x23 and x24 are scratch (x18 belongs to macOS).
//! The guest's flags and vector registers are the host's, so no code emitted here may change NZCV.
//!
//! Data-processing instructions run as they are with their register fields renamed. A load or
//! store first looks its page up in the software TLB, whose entries only ever name pages inside
//! the VM's memory. What is not translated ends the block, and the kernel's emulator runs it.

use super::{Block, Kind, STATE, Site};

/// TLB entries hold the page number.
pub const TAG_SHIFT: u32 = 0;

/// The guest's flags are the host's.
pub fn flags_in(nzcv: u32) -> u64 {
    nzcv as u64
}
pub fn flags_out(flags: u64) -> u32 {
    flags as u32
}

const S: u32 = 25;
const CTR: u32 = 26;
const GSP: u32 = 27;
const TLB: u32 = 28;
const T0: u32 = 16;
const T1: u32 = 17;
const T2: u32 = 23;
const T3: u32 = 24;
const ZR: u32 = 31;

const MAX_BLOCK: usize = 64;

fn spilled(g: u32) -> bool {
    matches!(g, 16 | 17 | 18 | 23..=28)
}

enum Cold {
    Site(usize),
    /// A conditional branch taken: give back the charge of what it skips and go on at the pc.
    Taken {
        target: u64,
        refund: u32,
    },
    /// The slot at x16 is not of the pc in x17: try the second place.
    Second,
    /// Leave for the pc in x17.
    Lookup,
    /// Leave for this pc.
    LookupAt(u64),
}

struct Asm<'a> {
    w: Vec<u32>,
    sites: Vec<Site>,
    site_base: usize,
    cold: Vec<(usize, Cold)>,
    /// As all of them here, less the address of the page.
    pc: u64,
    /// That address, if the code only has to run there.
    only: Option<u64>,
    n: u32,
    k: u32,
    code: &'a [u32],
}

fn bits(w: u32, hi: u32, lo: u32) -> u32 {
    (w >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

fn sext(v: u32, n: u32) -> i64 {
    (((v as u64) << (64 - n)) as i64) >> (64 - n)
}

fn set(w: u32, pos: u32, r: u32) -> u32 {
    (w & !(31 << pos)) | (r << pos)
}

const READ: u8 = 1;
const WRITE: u8 = 2;
/// Register 31 is SP here.
const SP: u8 = 4;

impl Asm<'_> {
    fn e(&mut self, w: u32) {
        self.w.push(w);
    }

    fn ldr_state(&mut self, rt: u32, off: usize) {
        self.e(0xF940_0000 | ((off / 8) as u32) << 10 | S << 5 | rt);
    }
    fn str_state(&mut self, rt: u32, off: usize) {
        self.e(0xF900_0000 | ((off / 8) as u32) << 10 | S << 5 | rt);
    }
    fn mov(&mut self, rd: u32, rm: u32) {
        self.e(0xAA00_03E0 | rm << 16 | rd);
    }

    fn mov_const(&mut self, rd: u32, v: u64) {
        let halves: Vec<u32> = (0..4).map(|i| (v >> (16 * i)) as u32 & 0xffff).collect();
        let ones = halves.iter().filter(|&&h| h == 0xffff).count();
        let zeros = halves.iter().filter(|&&h| h == 0).count();
        let (fill, base, flip) = if ones > zeros {
            (0xffff, 0x9280_0000, 0xffff)
        } else {
            (0, 0xD280_0000, 0)
        };
        let mut first = true;
        for (i, &h) in halves.iter().enumerate() {
            if h == fill {
                continue;
            }
            let hw = (i as u32) << 21;
            if first {
                self.e(base | hw | (h ^ flip) << 5 | rd);
                first = false;
            } else {
                self.e(0xF280_0000 | hw | h << 5 | rd);
            }
        }
        if first {
            self.e(base | rd);
        }
    }

    /// rd = rn + imm. Neither register may be 31. Clobbers x17 for a large imm.
    fn add_imm(&mut self, rd: u32, rn: u32, imm: i64) {
        let (op, abs) = if imm < 0 {
            (0xD100_0000, imm.unsigned_abs())
        } else {
            (0x9100_0000, imm as u64)
        };
        if abs < 4096 {
            self.e(op | (abs as u32) << 10 | rn << 5 | rd);
        } else {
            self.mov_const(T1, imm as u64);
            self.e(0x8B00_0000 | T1 << 16 | rn << 5 | rd);
        }
    }

    /// The host register that holds guest register g, loaded into tmp if it is spilled.
    fn get(&mut self, g: u32, tmp: u32) -> u32 {
        if spilled(g) {
            self.ldr_state(tmp, 8 * g as usize);
            tmp
        } else {
            g
        }
    }
    fn get_sp(&mut self, g: u32, tmp: u32) -> u32 {
        if g == 31 { GSP } else { self.get(g, tmp) }
    }
    /// The register to compute guest register g in; `put` completes the write.
    fn dst(g: u32, tmp: u32) -> u32 {
        if spilled(g) { tmp } else { g }
    }
    fn put(&mut self, g: u32, tmp: u32) {
        if spilled(g) {
            self.str_state(tmp, 8 * g as usize);
        }
    }

    fn set_const(&mut self, g: u32, v: u64) {
        if g != 31 {
            let d = Self::dst(g, T0);
            self.mov_const(d, v);
            self.put(g, T0);
        }
    }

    /// rd = the address of the page + pc. Clobbers x17, or x16 if rd is x17, for a pc beyond 16 MiB.
    fn mov_pc(&mut self, rd: u32, pc: u64) {
        if let Some(page) = self.only {
            self.mov_const(rd, page.wrapping_add(pc));
            return;
        }
        self.ldr_state(rd, STATE.page);
        let abs = (pc as i64).unsigned_abs();
        let op = if (pc as i64) < 0 {
            0xD100_0000
        } else {
            0x9100_0000
        };
        if abs >> 24 == 0 {
            let (high, low) = ((abs >> 12) as u32, abs as u32 & 0xfff);
            if high != 0 {
                self.e(op | 1 << 22 | high << 10 | rd << 5 | rd);
            }
            if low != 0 {
                self.e(op | low << 10 | rd << 5 | rd);
            }
        } else {
            let tmp = if rd == T1 { T0 } else { T1 };
            self.mov_const(tmp, pc);
            self.e(0x8B00_0000 | tmp << 16 | rd << 5 | rd);
        }
    }
    /// g = the address of the page + pc.
    fn set_pc(&mut self, g: u32, pc: u64) {
        if g != 31 {
            self.mov_pc(Self::dst(g, T0), pc);
            self.put(g, T0);
        }
    }

    /// Emits w with the register fields at the given positions renamed.
    fn renamed(&mut self, mut w: u32, fields: &[(u32, u8)]) {
        let temps = [T0, T1, T2, T3];
        let mut used: Vec<(u32, u32, bool)> = Vec::new(); // guest, temp, written
        for &(pos, role) in fields {
            let g = (w >> pos) & 31;
            if g == 31 {
                if role & SP != 0 {
                    w = set(w, pos, GSP);
                }
                continue;
            }
            if !spilled(g) {
                continue;
            }
            let i = match used.iter().position(|u| u.0 == g) {
                Some(i) => i,
                None => {
                    used.push((g, temps[used.len()], false));
                    used.len() - 1
                }
            };
            used[i].2 |= role & WRITE != 0;
            w = set(w, pos, used[i].1);
        }
        for &(g, t, _) in &used {
            // A register only written is loaded for nothing; it keeps this simple.
            self.ldr_state(t, 8 * g as usize);
        }
        self.e(w);
        for &(g, t, written) in &used {
            if written {
                self.str_state(t, 8 * g as usize);
            }
        }
    }

    fn site(&mut self, kind: Kind, pc: u64, refund: u32, at: usize) -> usize {
        self.sites.push(Site {
            kind,
            pc,
            refund,
            at: 4 * at,
        });
        self.site_base + self.sites.len() - 1
    }

    fn cold(&mut self, c: Cold) {
        let at = self.w.len() - 1;
        self.cold.push((at, c));
    }

    fn insn_pc(&self) -> u64 {
        self.pc + 4 * self.k as u64
    }

    fn leave(&mut self, site: usize) {
        self.e(0xD280_0000 | (site as u32 & 0xffff) << 5 | T1);
        self.e(0xF2A0_0000 | (site as u32 >> 16) << 5 | T1);
        self.ldr_state(T2, STATE.exit);
        self.e(0xD61F_0000 | T2 << 5);
    }

    /// The address in x16 is translated: x16 + x17 is the host's. Clobbers x23 and x24.
    fn translate(&mut self, write: bool, size: u32) {
        let retry = self.w.len();
        let last = if size > 1 {
            self.add_imm(T2, T0, size as i64 - 1);
            T2
        } else {
            T0
        };
        // ubfx x17, x16, #12, #TLB_BITS; add x17, x28, x17, lsl #5
        self.e(0xD340_0000 | 12 << 16 | (12 + super::TLB_BITS - 1) << 10 | T0 << 5 | T1);
        self.e(0x8B00_0000 | T1 << 16 | 5 << 10 | TLB << 5 | T1);
        // ldp x24, x17, [x17, #0 or #16]: tag and addend for this access.
        let pair = if write { 2 } else { 0 };
        self.e(0xA940_0000 | pair << 15 | T1 << 10 | T1 << 5 | T3);
        // eor x24, x24, last, lsr #12; cbnz x24, miss
        self.e(0xCA40_0000 | last << 16 | 12 << 10 | T3 << 5 | T3);
        self.e(0xB500_0000 | T3);
        let site = self.site(
            Kind::Miss { write, size },
            self.insn_pc(),
            self.n - self.k,
            retry,
        );
        self.cold(Cold::Site(site));
    }

    /// Leaves to the emulator unless the address in x16 is a multiple of size.
    fn aligned(&mut self, size: u32) {
        if size > 1 {
            // and x24, x16, #size-1; cbnz x24
            self.e(0x9240_0000 | (size.trailing_zeros() - 1) << 10 | T0 << 5 | T3);
            self.e(0xB500_0000 | T3);
            let site = self.site(Kind::Fallback, self.insn_pc(), self.n - self.k, 0);
            self.cold(Cold::Site(site));
        }
    }

    /// x16 = the host address, after `translate`.
    fn host_addr(&mut self) {
        self.e(0x8B00_0000 | T1 << 16 | T0 << 5 | T0);
    }

    fn address(&mut self, rn: u32, imm: i64) {
        let b = self.get_sp(rn, T0);
        if imm != 0 {
            self.add_imm(T0, b, imm);
        } else if b != T0 {
            self.mov(T0, b);
        }
    }

    fn write_back(&mut self, rn: u32, imm: i64) {
        let b = self.get_sp(rn, T0);
        self.add_imm(b, b, imm);
        if rn != 31 {
            self.put(rn, T0);
        }
    }

    /// Jumps to the pc in x17 through the jump cache.
    fn dispatch(&mut self) {
        // As jump_slot: eor x16, x17, x17, lsr #JUMP_MIX; ubfx x16, x16, #2, #JUMP_BITS
        self.e(0xCA40_0000 | T1 << 16 | super::JUMP_MIX << 10 | T1 << 5 | T0);
        self.e(0xD340_0000 | 2 << 16 | (2 + super::JUMP_BITS - 1) << 10 | T0 << 5 | T0);
        self.ldr_state(T2, STATE.jumps);
        self.e(0x8B00_0000 | T0 << 16 | 4 << 10 | T2 << 5 | T0);
        self.slot(0, Cold::Second);
    }

    /// Goes to the code in this place of the slot at x16 if it is of the pc in x17.
    fn slot(&mut self, place: u32, other: Cold) {
        self.e(0xA940_0000 | (2 * place) << 15 | T3 << 10 | T0 << 5 | T2); // ldp x23, x24, [x16]
        self.e(0xCA00_0000 | T1 << 16 | T2 << 5 | T2);
        self.e(0xB500_0000 | T2);
        self.cold(other);
        self.irq(Cold::Lookup);
        self.e(0x9274_CC00 | T1 << 5 | T1); // and x17, x17, #~0xfff
        self.str_state(T1, STATE.page);
        self.e(0xD61F_0000 | T3 << 5);
    }

    fn irq(&mut self, c: Cold) {
        self.ldr_state(T0, STATE.irq);
        self.e(0xB940_0000 | T0 << 5 | T0);
        self.e(0x3500_0000 | T0);
        self.cold(c);
    }

    fn jump(&mut self, target: u64) {
        if target >> 12 != self.pc >> 12 {
            self.mov_pc(T1, target);
            self.dispatch();
            return;
        }
        if target <= self.insn_pc() {
            self.irq(Cold::LookupAt(target));
        }
        // Patched into a branch once the target is translated.
        let at = self.w.len();
        let site = self.site(Kind::Link, target, 0, at);
        self.leave(site);
    }

    fn conditional(&mut self, w: u32, target: u64) {
        self.e(w);
        let refund = self.n - self.k - 1;
        self.cold(Cold::Taken { target, refund });
    }

    fn finish(mut self) -> Block {
        let mut i = 0;
        while i < self.cold.len() {
            let at = self.cold[i].0;
            let d = (self.w.len() - at) as u32;
            let w = self.w[at];
            // tbz/tbnz have 14 bits of offset, cbz/cbnz and b.cond 19.
            self.w[at] = if bits(w, 30, 25) == 0b011011 {
                (w & !(0x3fff << 5)) | (d & 0x3fff) << 5
            } else {
                (w & !(0x7ffff << 5)) | (d & 0x7ffff) << 5
            };
            match std::mem::replace(&mut self.cold[i].1, Cold::Lookup) {
                Cold::Site(s) => self.leave(s),
                Cold::Taken { target, refund } => {
                    if refund > 0 {
                        self.add_imm(CTR, CTR, refund as i64);
                    }
                    self.jump(target);
                }
                Cold::LookupAt(pc) => {
                    self.mov_pc(T1, pc);
                    self.lookup();
                }
                Cold::Second => self.slot(1, Cold::Lookup),
                Cold::Lookup => self.lookup(),
            }
            i += 1;
        }
        Block {
            code: self.w.iter().flat_map(|w| w.to_le_bytes()).collect(),
            sites: self.sites,
        }
    }

    fn lookup(&mut self) {
        self.str_state(T1, STATE.pc);
        let site = self.site(Kind::Lookup, 0, 0, 0);
        self.leave(site);
    }

    /// Emits instruction w; says whether the block ends with it. None: not translated.
    fn insn(&mut self, w: u32) -> Option<bool> {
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

    fn dp_imm(&mut self, w: u32) -> Option<()> {
        let sf = w >> 31;
        match bits(w, 25, 23) {
            0b000 | 0b001 => {
                let imm = sext(bits(w, 23, 5) << 2 | bits(w, 30, 29), 21);
                let v = if sf == 1 {
                    (imm as u64) << 12
                } else {
                    self.insn_pc().wrapping_add(imm as u64)
                };
                self.set_pc(w & 31, v);
            }
            0b010 => {
                let d = if bits(w, 29, 29) == 1 {
                    WRITE
                } else {
                    WRITE | SP
                };
                self.renamed(w, &[(5, READ | SP), (0, d)]);
            }
            0b100 => {
                // Neither a longer element than the register nor one of ones only is defined.
                let (n, ones) = (bits(w, 22, 22), bits(w, 15, 10));
                let len = (n << 6 | !ones & 63).checked_ilog2().unwrap_or(0);
                let all = (1 << len) - 1;
                if (sf == 0 && n == 1) || len == 0 || ones & all == all {
                    return None;
                }
                let d = if bits(w, 30, 29) == 3 {
                    WRITE
                } else {
                    WRITE | SP
                };
                self.renamed(w, &[(5, READ), (0, d)]);
            }
            0b101 => {
                if bits(w, 30, 29) == 1 || (sf == 0 && bits(w, 22, 22) == 1) {
                    return None;
                }
                self.renamed(w, &[(0, READ | WRITE)]);
            }
            0b110 => {
                if bits(w, 30, 29) == 3
                    || bits(w, 22, 22) != sf
                    || (sf == 0 && (bits(w, 21, 21) == 1 || bits(w, 15, 15) == 1))
                {
                    return None;
                }
                self.renamed(w, &[(5, READ), (0, READ | WRITE)]);
            }
            0b111 => {
                if bits(w, 30, 29) != 0
                    || bits(w, 21, 21) != 0
                    || bits(w, 22, 22) != sf
                    || (sf == 0 && bits(w, 15, 15) == 1)
                {
                    return None;
                }
                self.renamed(w, &[(5, READ), (16, READ), (0, WRITE)]);
            }
            _ => return None,
        }
        Some(())
    }

    fn dp_reg(&mut self, w: u32) -> Option<()> {
        const RRR: &[(u32, u8)] = &[(5, READ), (16, READ), (0, WRITE)];
        let sf = w >> 31;
        if bits(w, 28, 28) == 0 {
            if sf == 0 && bits(w, 24, 24) == 0 && bits(w, 15, 15) == 1 {
                return None;
            }
            if bits(w, 24, 24) == 0 {
                self.renamed(w, RRR);
            } else if bits(w, 21, 21) == 0 {
                if bits(w, 23, 22) == 3 || (sf == 0 && bits(w, 15, 15) == 1) {
                    return None;
                }
                self.renamed(w, RRR);
            } else {
                if bits(w, 23, 22) != 0 || bits(w, 12, 10) > 4 {
                    return None;
                }
                let d = if bits(w, 29, 29) == 1 {
                    WRITE
                } else {
                    WRITE | SP
                };
                self.renamed(w, &[(5, READ | SP), (16, READ), (0, d)]);
            }
            return Some(());
        }
        match bits(w, 24, 21) {
            0b0000 if bits(w, 15, 10) == 0 => self.renamed(w, RRR),
            0b0010 if bits(w, 29, 29) == 1 && bits(w, 10, 10) == 0 && bits(w, 4, 4) == 0 => {
                if bits(w, 11, 11) == 1 {
                    self.renamed(w, &[(5, READ)]);
                } else {
                    self.renamed(w, &[(5, READ), (16, READ)]);
                }
            }
            0b0100 if bits(w, 29, 29) == 0 && bits(w, 11, 11) == 0 => self.renamed(w, RRR),
            0b0110 if bits(w, 29, 29) == 0 => {
                let op = bits(w, 15, 10);
                if bits(w, 30, 30) == 0 {
                    let crc = op >> 3 == 0b010 && (op & 3 == 3) == (sf == 1);
                    if !(matches!(op, 2 | 3 | 8..=11) || crc) {
                        return None;
                    }
                    self.renamed(w, RRR);
                } else {
                    if bits(w, 20, 16) != 0 || op > 5 || (sf == 0 && op == 3) {
                        return None;
                    }
                    self.renamed(w, &[(5, READ), (0, WRITE)]);
                }
            }
            0b1000 if bits(w, 30, 29) == 0 => {
                self.renamed(w, &[(5, READ), (16, READ), (10, READ), (0, WRITE)])
            }
            0b1001 | 0b1101 if sf == 1 && bits(w, 30, 29) == 0 => {
                self.renamed(w, &[(5, READ), (16, READ), (10, READ), (0, WRITE)])
            }
            0b1010 | 0b1110 if sf == 1 && bits(w, 30, 29) == 0 && bits(w, 15, 10) == 31 => {
                self.renamed(w, RRR)
            }
            _ => return None,
        }
        Some(())
    }

    fn simd(&mut self, w: u32) -> Option<()> {
        if !crate::simd::known(w) {
            return None;
        }
        let top = bits(w, 28, 24);
        if top == 0b11110 && bits(w, 30, 29) == 0 {
            let int_form = bits(w, 21, 21) == 1 && bits(w, 15, 10) == 0;
            if bits(w, 21, 21) == 0 || int_form {
                // Conversions and moves between general and vector registers.
                match bits(w, 18, 16) {
                    0b010 | 0b011 | 0b111 => self.renamed(w, &[(5, READ)]),
                    _ => self.renamed(w, &[(0, WRITE)]),
                }
                return Some(());
            }
        }
        if bits(w, 31, 31) == 0
            && bits(w, 28, 21) == 0b0111_0000
            && bits(w, 15, 15) == 0
            && bits(w, 10, 10) == 1
        {
            // DUP, INS, SMOV, UMOV.
            if bits(w, 29, 29) == 0 {
                match bits(w, 14, 11) {
                    0b0001 | 0b0011 => {
                        self.renamed(w, &[(5, READ)]);
                        return Some(());
                    }
                    0b0101 | 0b0111 => {
                        self.renamed(w, &[(0, WRITE)]);
                        return Some(());
                    }
                    _ => {}
                }
            }
        }
        self.e(w);
        Some(())
    }

    fn branch(&mut self, w: u32) -> Option<bool> {
        let pc = self.insn_pc();
        if bits(w, 30, 26) == 0b00101 {
            if w >> 31 == 1 {
                self.set_pc(30, pc + 4);
            }
            self.jump(pc.wrapping_add((sext(bits(w, 25, 0), 26) << 2) as u64));
            return Some(true);
        }
        if bits(w, 30, 25) == 0b011010 {
            let r = self.get(w & 31, T0);
            let target = pc.wrapping_add((sext(bits(w, 23, 5), 19) << 2) as u64);
            self.conditional((w & 0xff00_0000) | r, target);
            return Some(false);
        }
        if bits(w, 30, 25) == 0b011011 {
            let r = self.get(w & 31, T0);
            let target = pc.wrapping_add((sext(bits(w, 18, 5), 14) << 2) as u64);
            self.conditional((w & 0xfff8_0000) | r, target);
            return Some(false);
        }
        if w >> 24 == 0x54 && w & 0x10 == 0 {
            let target = pc.wrapping_add((sext(bits(w, 23, 5), 19) << 2) as u64);
            self.conditional(w & 0xff00_001f, target);
            return Some(false);
        }
        // BR, BLR, RET
        if matches!(w & 0xffff_fc1f, 0xD61F_0000 | 0xD63F_0000 | 0xD65F_0000) {
            let g = bits(w, 9, 5);
            let r = self.get(g, T1);
            if r != T1 {
                self.mov(T1, r);
            }
            if w & 0xffff_fc1f == 0xD63F_0000 {
                self.set_pc(30, pc + 4);
            }
            self.dispatch();
            return Some(true);
        }
        let rt = w & 31;
        match w & !31 {
            0xD53B_D040 => {
                // MRS TPIDR_EL0
                if rt != 31 {
                    let d = Self::dst(rt, T0);
                    self.ldr_state(d, STATE.tpidr);
                    self.put(rt, T0);
                }
            }
            0xD51B_D040 => {
                let r = self.get(rt, T0);
                self.str_state(r, STATE.tpidr);
            }
            0xD53B_00E0 => self.set_const(rt, 4), // DCZID_EL0: 64-byte blocks
            0xD53B_4200 | 0xD53B_4400 | 0xD53B_4420 => self.renamed(w, &[(0, WRITE)]),
            0xD51B_4200 | 0xD51B_4420 => self.renamed(w, &[(0, READ)]),
            0xD50B_7420 => {
                // DC ZVA
                let r = self.get(rt, T0);
                self.e(0x9200_0000 | 1 << 22 | 58 << 16 | 57 << 10 | r << 5 | T0);
                self.translate(true, 64);
                self.host_addr();
                for i in 0..4 {
                    self.e(0xA900_0000 | (2 * i) << 15 | ZR << 10 | T0 << 5 | ZR);
                }
            }
            _ if w & 0xffff_f01f == 0xD503_201F => {} // hints
            _ if matches!(w & 0xffff_f0ff, 0xD503_30BF | 0xD503_309F) => self.e(w), // DMB, DSB
            _ => return None,
        }
        Some(false)
    }

    fn memory(&mut self, w: u32) -> Option<()> {
        let (rn, rt) = (bits(w, 9, 5), w & 31);
        let v = bits(w, 26, 26);
        match (bits(w, 29, 27), bits(w, 25, 24)) {
            (0b001, 0b00) if v == 0 => self.exclusive(w),
            (0b001, 0b00 | 0b01) if v == 1 && w >> 31 == 0 => self.structures(w),
            (0b011, 0b00) => {
                let opc = w >> 30;
                let at = self
                    .insn_pc()
                    .wrapping_add((sext(bits(w, 23, 5), 19) << 2) as u64);
                let (size, op) = match (v, opc) {
                    (0, 0) => (4, 0xB860_0800),
                    (0, 1) => (8, 0xF860_0800),
                    (0, 2) => (4, 0xB8A0_0800),
                    (0, _) => return Some(()), // PRFM
                    (_, 0) => (4, 0xBC60_0800),
                    (_, 1) => (8, 0xFC60_0800),
                    (_, 2) => (16, 0x3CE0_0800),
                    _ => return None,
                };
                self.mov_pc(T0, at);
                self.translate(false, size);
                self.transfer(op, v, rt, true);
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
                    return if v == 0 { self.atomic(w) } else { None };
                }
                let (scale, load) = if v == 1 {
                    let scale = (opc >> 1) << 2 | size;
                    if scale > 4 {
                        return None;
                    }
                    (scale, opc & 1 == 1)
                } else {
                    if size == 3 && opc >= 2 {
                        let prfm = opc == 2 && !(form == 0 && reg == 0 && kind != 0);
                        return if prfm { Some(()) } else { None };
                    }
                    if size == 2 && opc == 3 {
                        return None;
                    }
                    (size, opc != 0)
                };
                let mut after = None;
                if form == 1 {
                    self.address(rn, (bits(w, 21, 10) << scale) as i64);
                } else if reg == 1 {
                    let ext = bits(w, 15, 13);
                    if kind != 2 || ext & 2 == 0 {
                        return None;
                    }
                    let b = self.get_sp(rn, T0);
                    let m = self.get(bits(w, 20, 16), T1);
                    let shift = bits(w, 12, 12) * scale;
                    self.e(0x8B20_0000 | m << 16 | ext << 13 | shift << 10 | b << 5 | T0);
                } else {
                    let imm = sext(bits(w, 20, 12), 9);
                    if kind == 2 || (kind != 0 && v == 0 && rt == rn && rn != 31) {
                        return None;
                    }
                    self.address(rn, if kind == 1 { 0 } else { imm });
                    if kind != 0 {
                        after = Some(imm);
                    }
                }
                self.translate(!load, 1 << scale);
                let op = (w & 0xFFC0_0000 & !(1 << 24)) | 0x0020_0800;
                self.transfer(op, v, rt, load);
                if let Some(imm) = after {
                    self.write_back(rn, imm);
                }
                Some(())
            }
            _ => None,
        }
    }

    /// The register-offset load or store op of rt at [x16, x17] (LSL #0).
    fn transfer(&mut self, op: u32, v: u32, rt: u32, load: bool) {
        let op = op | 0x6000 | T1 << 16 | T0 << 5;
        if v == 1 {
            self.e(op | rt);
        } else if load {
            self.e(op | Self::dst(rt, T2));
            self.put(rt, T2);
        } else {
            let r = self.get(rt, T2);
            self.e(op | r);
        }
    }

    fn pair(&mut self, w: u32) -> Option<()> {
        let (opc, v, mode, load) = (
            w >> 30,
            bits(w, 26, 26),
            bits(w, 24, 23),
            bits(w, 22, 22) == 1,
        );
        let (rt2, rn, rt) = (bits(w, 14, 10), bits(w, 9, 5), w & 31);
        if opc == 3 || (v == 0 && opc == 1 && (!load || mode == 0)) {
            return None;
        }
        let wb = mode & 1 == 1;
        if wb && v == 0 && rn != 31 && (rn == rt || rn == rt2) {
            return None;
        }
        if load && rt == rt2 {
            return None;
        }
        let size = if v == 1 {
            4 << opc
        } else if opc == 2 {
            8
        } else {
            4
        };
        let imm = sext(bits(w, 21, 15), 7) * size as i64;
        self.address(rn, if mode == 1 { 0 } else { imm });
        self.translate(!load, 2 * size);
        self.host_addr();
        let op = opc << 30 | 0x2900_0000 | v << 26 | (load as u32) << 22 | T0 << 5;
        if v == 1 {
            self.e(op | rt2 << 10 | rt);
        } else if load {
            self.e(op | Self::dst(rt2, T3) << 10 | Self::dst(rt, T2));
            self.put(rt, T2);
            self.put(rt2, T3);
        } else {
            let a = self.get(rt, T2);
            let b = self.get(rt2, T3);
            self.e(op | b << 10 | a);
        }
        if wb {
            self.write_back(rn, imm);
        }
        Some(())
    }

    fn structures(&mut self, w: u32) -> Option<()> {
        let (rn, rm) = (bits(w, 9, 5), bits(w, 20, 16));
        let (q, load, post) = (bits(w, 30, 30), bits(w, 22, 22) == 1, bits(w, 23, 23) == 1);
        let bytes = if bits(w, 24, 24) == 0 {
            if bits(w, 21, 21) == 1 {
                return None;
            }
            let regs = match bits(w, 15, 12) {
                0b0000 | 0b0010 => 4,
                0b0100 | 0b0110 => 3,
                0b0111 => 1,
                0b1000 | 0b1010 => 2,
                _ => return None,
            };
            // Only LD1 and ST1 have single elements of 64 bits.
            if bits(w, 11, 10) == 3 && q == 0 && bits(w, 13, 12) == 0 {
                return None;
            }
            regs * (8 << q)
        } else {
            let (op, size) = (bits(w, 15, 13), bits(w, 11, 10));
            let regs = ((op & 1) << 1 | bits(w, 21, 21)) + 1;
            let elem = match (op >> 1, size) {
                (0, _) => 1,
                (1, 0 | 2) => 2,
                (2, 0) => 4,
                (2, 1) if bits(w, 12, 12) == 0 => 8,
                (3, _) if load && bits(w, 12, 12) == 0 => 1 << size,
                _ => return None,
            };
            regs * elem
        };
        if !post && rm != 0 {
            return None;
        }
        self.address(rn, 0);
        self.translate(!load, bytes);
        self.host_addr();
        self.e(set(w & !(1 << 23 | 31 << 16), 5, T0));
        if post {
            if rm == 31 {
                self.write_back(rn, bytes as i64);
            } else {
                let b = self.get_sp(rn, T0);
                let m = self.get(rm, T1);
                self.e(0x8B00_0000 | m << 16 | b << 5 | b);
                if rn != 31 {
                    self.put(rn, T0);
                }
            }
        }
        Some(())
    }

    fn atomic(&mut self, w: u32) -> Option<()> {
        let (size, rs, rn, rt) = (w >> 30, bits(w, 20, 16), bits(w, 9, 5), w & 31);
        let op = bits(w, 15, 12);
        let ldapr = op == 0b1100 && rs == 31 && bits(w, 23, 22) == 2;
        if op > 8 && !ldapr {
            return None;
        }
        self.address(rn, 0);
        self.aligned(1 << size);
        self.translate(!ldapr, 1 << size);
        self.host_addr();
        let s = self.get(rs, T2);
        self.e(set(set(set(w, 16, s), 5, T0), 0, Self::dst(rt, T3)));
        self.put(rt, T3);
        Some(())
    }

    fn exclusive(&mut self, w: u32) -> Option<()> {
        let size = w >> 30;
        let bytes = 1 << size;
        let (rs, rn, rt) = (bits(w, 20, 16), bits(w, 9, 5), w & 31);
        let load = bits(w, 22, 22) == 1;
        match (bits(w, 23, 23), bits(w, 21, 21)) {
            (1, 0) => {
                // LDAR, STLR
                self.address(rn, 0);
                self.aligned(bytes);
                self.translate(!load, bytes);
                self.host_addr();
                if load {
                    self.e(set(set(w, 5, T0), 0, Self::dst(rt, T2)));
                    self.put(rt, T2);
                } else {
                    let r = self.get(rt, T2);
                    self.e(set(set(w, 5, T0), 0, r));
                }
            }
            (1, 1) if bits(w, 14, 10) == 31 => {
                // CAS
                self.address(rn, 0);
                self.aligned(bytes);
                self.translate(true, bytes);
                self.host_addr();
                let s = self.get(rs, T2);
                let r = self.get(rt, T3);
                self.e(set(set(set(w, 16, s), 5, T0), 0, r));
                self.put(rs, T2);
            }
            (0, 0) if load => {
                // LDXR, LDAXR: what was read is what the store-exclusive expects to find.
                self.address(rn, 0);
                self.aligned(bytes);
                self.translate(false, bytes);
                self.str_state(T0, STATE.reserved);
                self.host_addr();
                // LDAR of the size
                self.e(size << 30 | 0x08DF_FC00 | T0 << 5 | T2);
                self.str_state(T2, STATE.reserved + 8);
                if rt != 31 {
                    let d = Self::dst(rt, T2);
                    if d != T2 {
                        self.mov(d, T2);
                    }
                    self.put(rt, T2);
                }
            }
            (0, 0) => {
                // STXR, STLXR
                self.address(rn, 0);
                self.aligned(bytes);
                self.translate(true, bytes);
                self.ldr_state(T2, STATE.reserved);
                self.e(0xCA00_0000 | T0 << 16 | T2 << 5 | T2);
                let first = self.w.len();
                self.e(0xB500_0000 | T2);
                self.host_addr();
                self.ldr_state(T2, STATE.reserved + 8);
                self.mov(T3, T2);
                let r = self.get(rt, T1);
                // CASAL x23, r, [x16]
                self.e(size << 30 | 0x08E0_FC00 | T2 << 16 | T0 << 5 | r);
                self.e(0xCA00_0000 | T3 << 16 | T2 << 5 | T2);
                let second = self.w.len();
                self.e(0xB500_0000 | T2);
                self.e(0xD280_0000 | T3); // stored: 0
                self.e(0x1400_0002);
                let failed = self.w.len();
                self.e(0xD280_0000 | 1 << 5 | T3);
                for at in [first, second] {
                    self.w[at] |= ((failed - at) as u32) << 5;
                }
                self.e(0x9280_0000 | T2); // the monitor is closed: an address of all ones
                self.str_state(T2, STATE.reserved);
                if rs != 31 {
                    if spilled(rs) {
                        self.put(rs, T3);
                    } else {
                        self.mov(rs, T3);
                    }
                }
            }
            _ => return None,
        }
        Some(())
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
    // Charging and side exits need the length first: try, and shorten to what was taken.
    loop {
        let mut a = Asm {
            w: Vec::with_capacity(512),
            sites: Vec::new(),
            site_base,
            cold: Vec::new(),
            pc,
            only,
            n: n as u32,
            k: 0,
            code: &code[..n],
        };
        // sub x26, x26, #n; tbnz x26, #63
        a.e(0xD100_0000 | (n as u32) << 10 | CTR << 5 | CTR);
        a.e(0xB7F8_0000 | CTR);
        let budget = a.site(Kind::Budget, pc, n as u32, 0);
        a.cold(Cold::Site(budget));
        let mut taken = 0;
        let mut ended = false;
        let mut unknown = false;
        for k in 0..n {
            a.k = k as u32;
            match a.insn(a.code[k]) {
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
            // Go straight to the emulator if it has to run what follows.
            unknown |= code.get(n).is_some_and(|&w| is_unknown(next, w));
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

fn is_unknown(pc: u64, w: u32) -> bool {
    let mut a = Asm {
        w: Vec::new(),
        sites: Vec::new(),
        site_base: 0,
        cold: Vec::new(),
        pc,
        only: None,
        n: 1,
        k: 0,
        code: &[],
    };
    a.insn(w).is_none()
}

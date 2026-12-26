//! Runs the same instructions through the translator of this host and compares what they leave
//! with what an A64 processor left: there, `record` writes `arm64-results.bin` from the
//! instructions as the processor runs them.

use super::*;

/// (value, mask of the bits to choose at random)
type Template = (u32, u32);

const D: u32 = 0x1f;
const N: u32 = 0x3e0;
const M: u32 = 0x1f_0000;
const RA: u32 = 0x7c00;
const SF: u32 = 1 << 31;
const Q: u32 = 1 << 30;
const NZ: u32 = 0xf000;

/// Integer instructions, and what uses the flags.
const INTEGER: &[Template] = &[
    (0x1000_0000, SF | 0x60ff_ffe0 | D),     // ADR, ADRP
    (0x1100_0000, SF | 0x607f_fc00 | N | D), // ADD, SUB (immediate)
    (0x1100_0000, SF | 0x607f_fc00 | N | D),
    (0x9240_0000, 0x6000_0000 | 0x003f_7c00 | N | D), // logical (immediate), below: 32-bit
    (0x1200_0000, 0x6000_0000 | 0x001f_7800 | N | D),
    (0x9200_0000, 0x6000_0000 | 0x003f_3c00 | N | D),
    (0x5280_0000, 0x203f_ffe0 | D), // MOVZ, MOVK
    (0xd280_0000, 0x207f_ffe0 | D),
    (0x1280_0000, 0x003f_ffe0 | D), // MOVN
    (0x9280_0000, 0x007f_ffe0 | D),
    (0x1300_0000, 0x001f_7c00 | N | D), // SBFM, BFM, UBFM
    (0x3300_0000, 0x001f_7c00 | N | D),
    (0x5300_0000, 0x001f_7c00 | N | D),
    (0x9340_0000, 0x003f_fc00 | N | D),
    (0xb340_0000, 0x003f_fc00 | N | D),
    (0xd340_0000, 0x003f_fc00 | N | D),
    (0x1380_0000, M | 0x7c00 | N | D), // EXTR
    (0x93c0_0000, M | 0xfc00 | N | D),
    (0x0a00_0000, 0x60e0_0000 | M | 0x7c00 | N | D), // logical (shifted)
    (0x8a00_0000, 0x60e0_0000 | M | 0xfc00 | N | D),
    (0x2a00_03e0, SF | M | D),                       // MOV
    (0x0b00_0000, 0x6040_0000 | M | 0x7c00 | N | D), // ADD, SUB (shifted: LSL, ASR)
    (0x0b00_0000, 0x6080_0000 | M | 0x7c00 | N | D),
    (0x8b00_0000, 0x6040_0000 | M | 0xfc00 | N | D),
    (0x8b00_0000, 0x6080_0000 | M | 0xfc00 | N | D),
    (0x0b00_0000, SF | 0x6000_0000 | M | N | D),
    (0x0b20_0000, SF | 0x6000_0000 | M | 0xec00 | N | D), // extended
    (0x0b20_1000, SF | 0x6000_0000 | M | 0xe000 | N | D),
    (0x1a00_0000, SF | 0x6000_0000 | M | N | D), // ADC, SBC
    (0x3a40_0000, SF | Q | M | 0x0800 | NZ | N | 15), // CCMP, CCMN
    (0x1a80_0000, SF | Q | M | NZ | 0x400 | N | D), // CSEL and its kin
    (0x1a80_0000, SF | Q | M | NZ | 0x400 | N | D),
    (0x1ac0_0800, SF | M | 0x400 | N | D), // UDIV, SDIV
    (0x1ac0_2000, SF | M | 0xc00 | N | D), // LSLV to RORV
    (0x1ac0_4000, M | 0x1000 | N | D),     // CRC32B, CRC32CB
    (0x1ac0_4400, M | 0x1000 | N | D),
    (0x1ac0_4800, M | 0x1000 | N | D),
    (0x9ac0_4c00, M | 0x1000 | N | D),
    (0x5ac0_0000, SF | 0x400 | N | D), // RBIT, REV16
    (0x5ac0_0800, SF | N | D),         // REV, REV32
    (0xdac0_0c00, N | D),
    (0x5ac0_1000, SF | 0x400 | N | D),           // CLZ, CLS
    (0x1b00_0000, SF | M | 0x8000 | RA | N | D), // MADD, MSUB
    (0x9b20_0000, 0x0080_0000 | M | 0x8000 | RA | N | D), // SMADDL and its kin
    (0x9b40_7c00, 0x0080_0000 | M | N | D),      // SMULH, UMULH
    (0xd53b_d040, D),                            // MRS TPIDR_EL0
    (0xd53b_00e0, D),
];

/// Branches, taken or not, to a place in the page.
const BRANCHES: &[Template] = &[
    (0x5400_0000, 0x07e0 | 15),          // B.cond
    (0x3400_0000, SF | 0x0100_07e0 | D), // CBZ, CBNZ
    (0x3600_0000, SF | 0x01f8_07e0 | D), // TBZ, TBNZ
];

const FP: &[Template] = &[
    (0x1e20_0800, 0x0040_f000 | M | N | D), // see `allowed`
    (0x1e20_4000, 0x0040_0000 | 0x001f_8000 | N | D),
    (0x1e20_2000, 0x0040_0000 | M | N | 0x10), // FCMP
    (0x1e20_2008, 0x0040_0000 | N | 0x10),
    (0x1e20_0c00, 0x0040_0000 | M | NZ | N | D),  // FCSEL
    (0x1e20_1000, 0x0040_0000 | 0x001f_e000 | D), // FMOV (immediate)
    (0x1f00_0000, 0x0060_0000 | M | 0x8000 | RA | N | D), // FMADD and its kin
    (0x1e22_0000, SF | 0x0041_0000 | N | D),      // SCVTF, UCVTF
    (0x1e20_0000, SF | 0x0059_0000 | N | D),      // FCVTxS, FCVTxU
    (0x1e38_0000, SF | 0x0041_0000 | N | D),
    (0x1e26_0000, 0x0001_0000 | N | D), // FMOV
    (0x9e66_0000, 0x0001_0000 | N | D),
    (0x9eae_0000, 0x0001_0000 | N | D),
    (0x0e20_d400, Q | 0x0080_0000 | M | N | D), // FADD, FSUB
    (0x4e60_d400, 0x0080_0000 | M | N | D),
    (0x2e20_dc00, Q | M | N | D), // FMUL
    (0x6e60_dc00, M | N | D),
    (0x6e20_fc00, 0x0040_0000 | M | N | D),     // FDIV
    (0x0e20_cc00, Q | 0x0080_0000 | M | N | D), // FMLA, FMLS
    (0x4e60_cc00, 0x0080_0000 | M | N | D),
    (0x0ea0_f800, Q | 0x2000_0000 | N | D), // FABS, FNEG
    (0x4ee0_f800, 0x2000_0000 | N | D),
    (0x0e21_d800, Q | N | D), // SCVTF
];

const U: u32 = 1 << 29;
const VECTOR: &[Template] = &[
    (0x0e20_1c00, Q | U | 0x00c0_0000 | M | N | D), // logical
    (0x0e20_3400, Q | U | 0x0040_0000 | M | 0x800 | N | D), // CMGT, CMGE
    (0x4e20_3400, U | 0x00c0_0000 | M | 0x800 | N | D),
    (0x0e20_6400, Q | U | 0x0040_0000 | M | 0x800 | N | D), // MAX, MIN
    (0x0ea0_6400, Q | U | M | 0x800 | N | D),
    (0x0e20_8400, Q | U | 0x0040_0000 | M | 0x800 | N | D), // ADD, SUB, CMTST, CMEQ
    (0x4e20_8400, U | 0x00c0_0000 | M | 0x800 | N | D),
    (0x5ee0_8400, U | M | 0x800 | N | D),
    (0x5ee0_3400, U | M | 0x800 | N | D),
    (0x0e20_9400, Q | U | 0x0040_0000 | M | N | D), // MLA, MLS
    (0x0ea0_9400, Q | U | M | N | D),
    (0x0e20_9c00, Q | 0x0040_0000 | M | N | D), // MUL
    (0x0ea0_9c00, Q | M | N | D),
    (0x0e20_a400, Q | U | 0x0040_0000 | M | 0x800 | N | D), // MAXP, MINP
    (0x0ea0_a400, Q | U | M | 0x800 | N | D),
    (0x0e20_bc00, Q | 0x0040_0000 | M | N | D), // ADDP
    (0x4e20_bc00, 0x00c0_0000 | M | N | D),
    (0x0e20_0c00, Q | U | 0x0040_0000 | M | 0x2000 | N | D), // QADD, QSUB
    (0x5e20_0c00, U | 0x0040_0000 | M | 0x2000 | N | D),
    (0x2e20_1400, Q | 0x0040_0000 | M | N | D), // URHADD
    (0x0e20_0800, Q | 0x0040_0000 | N | D),     // REV64
    (0x0ea0_0800, Q | N | D),
    (0x2e20_0800, Q | 0x0040_0000 | N | D),     // REV32
    (0x0e20_1800, Q | N | D),                   // REV16
    (0x0e20_2800, Q | U | 0x0040_0000 | N | D), // ADDLP
    (0x0ea0_2800, Q | U | N | D),
    (0x0e20_5800, Q | U | N | D),               // CNT, NOT
    (0x0e20_8800, Q | U | 0x0040_1000 | N | D), // compare with zero
    (0x4e20_8800, U | 0x00c0_1000 | N | D),
    (0x4e20_a800, 0x00c0_0000 | N | D),
    (0x4e20_b800, U | 0x00c0_0000 | N | D), // ABS, NEG
    (0x0e20_b800, Q | U | 0x0040_0000 | N | D),
    (0x0e21_2800, Q | 0x0040_0000 | N | D), // XTN
    (0x0ea1_2800, Q | N | D),
    (0x0e31_b800, Q | 0x0040_0000 | N | D), // ADDV
    (0x4eb1_b800, N | D),
    (0x2e30_3800, Q | N | D),                   // UADDLV
    (0x0e30_a800, Q | U | 0x0041_0000 | N | D), // MAXV, MINV
    (0x4eb0_a800, U | 0x0001_0000 | N | D),
    (0x0e20_0000, Q | U | 0x0040_0000 | M | 0x3000 | N | D), // ADDL to SUBW
    (0x0ea0_0000, Q | U | M | 0x3000 | N | D),
    (0x0e20_8000, Q | U | 0x0040_0000 | M | 0x2000 | N | D), // MLAL, MLSL
    (0x0ea0_8000, Q | U | M | 0x2000 | N | D),
    (0x0e20_c000, Q | U | 0x0040_0000 | M | N | D), // MULL
    (0x0ea0_c000, Q | U | M | N | D),
    (0x0ee0_e000, Q | M | N | D),       // PMULL
    (0x4e01_0400, 0x001e_0800 | N | D), // DUP, INS (general), by element size
    (0x0e01_0400, Q | 0x001e_0000 | N | D),
    (0x4e02_0400, 0x001c_0800 | N | D),
    (0x0e04_0400, Q | 0x0018_0000 | N | D),
    (0x4e04_1c00, 0x0018_0000 | N | D),
    (0x4e08_1c00, 0x0010_0000 | N | D),
    (0x5e01_0400, 0x001e_0000 | N | D),
    (0x5e08_0400, 0x0010_0000 | N | D),
    (0x0e01_2c00, Q | 0x001e_0000 | N | D), // SMOV
    (0x0e02_2c00, Q | 0x001c_0000 | N | D),
    (0x4e04_2c00, 0x0018_0000 | N | D),
    (0x0e01_3c00, 0x001e_0000 | N | D), // UMOV
    (0x0e02_3c00, 0x001c_0000 | N | D),
    (0x0e04_3c00, 0x0018_0000 | N | D),
    (0x4e08_3c00, 0x0010_0000 | N | D),
    (0x6e01_0400, 0x001e_7800 | N | D), // INS (element)
    (0x6e08_0400, 0x0010_4000 | N | D),
    (0x2e00_0000, M | 0x3800 | N | D), // EXT
    (0x6e00_0000, M | 0x7800 | N | D),
    (0x0e00_1800, Q | 0x0040_0000 | M | 0x4000 | N | D), // UZP, TRN, ZIP
    (0x4e00_1800, 0x00c0_0000 | M | 0x4000 | N | D),
    (0x0e00_2800, Q | 0x0040_0000 | M | 0x4000 | N | D),
    (0x4e00_2800, 0x00c0_0000 | M | 0x4000 | N | D),
    (0x0e00_3800, Q | 0x0040_0000 | M | 0x4000 | N | D),
    (0x4e00_3800, 0x00c0_0000 | M | 0x4000 | N | D),
    (0x0e00_0000, Q | M | N | D),               // TBL
    (0x0f00_0400, Q | U | 0x0007_7000 | N | D), // MOVI and its kin
    (0x0f00_8400, Q | U | 0x0007_3000 | N | D),
    (0x0f00_c400, Q | U | 0x0007_1000 | N | D),
    (0x0f00_e400, Q | U | 0x0007_0000 | N | D),
    (0x4f00_f400, U | 0x0007_0000 | N | D),
    (0x0f08_0400, Q | U | 0x0007_1000 | N | D), // SHR, SRA
    (0x0f10_0400, Q | U | 0x000f_1000 | N | D),
    (0x0f20_0400, Q | U | 0x001f_1000 | N | D),
    (0x4f40_0400, U | 0x003f_1000 | N | D),
    (0x5f40_0400, U | 0x003f_1000 | N | D),
    (0x0f08_5400, Q | U | 0x0007_0000 | N | D), // SHL, SLI
    (0x0f10_5400, Q | U | 0x000f_0000 | N | D),
    (0x0f20_5400, Q | U | 0x001f_0000 | N | D),
    (0x4f40_5400, U | 0x003f_0000 | N | D),
    (0x5f40_5400, U | 0x003f_0000 | N | D),
    (0x2f08_4400, Q | 0x0007_0000 | N | D), // SRI
    (0x2f20_4400, Q | 0x001f_0000 | N | D),
    (0x7f40_4400, 0x003f_0000 | N | D),
    (0x0f08_8400, Q | 0x0007_0000 | N | D), // SHRN
    (0x0f10_8400, Q | 0x000f_0000 | N | D),
    (0x0f20_8400, Q | 0x001f_0000 | N | D),
    (0x0f08_a400, Q | U | 0x0007_0000 | N | D), // SHLL
    (0x0f10_a400, Q | U | 0x000f_0000 | N | D),
    (0x0f20_a400, Q | U | 0x001f_0000 | N | D),
    (0x4e28_4800, 0x3000 | N | D),     // AES
    (0x5e00_0000, M | 0x3000 | N | D), // SHA-1, SHA-256
    (0x5e00_4000, M | 0x1000 | N | D),
    (0x5e00_6000, M | N | D),
    (0x5e28_0800, 0x1000 | N | D),
    (0x5e28_2800, N | D),
    (0xce60_8000, M | 0x0400 | N | D), // SHA-512
    (0xce60_8800, M | N | D),
    (0xcec0_8000, N | D),
];

const MEMORY: &[Template] = &[
    (0x3900_0000, 0xc0c0_0000 | 0x001c_0c00 | N | D), // unsigned offset
    (0x3d00_0000, 0xc0c0_0000 | 0x000c_0c00 | N | D),
    (0x3820_6800, 0xc0c0_0000 | M | 0x9000 | N | D), // register offset
    (0x3820_4800, 0xc0c0_0000 | M | 0x9000 | N | D),
    (0x3c20_6800, 0xc0c0_0000 | M | 0x9000 | N | D),
    (0x3800_0000, 0xc0c0_0000 | 0x001f_f000 | N | D), // unscaled
    (0x3c00_0000, 0xc0c0_0000 | 0x001f_f000 | N | D),
    (0x3800_0400, 0xc0c0_0000 | 0x001f_f800 | N | D), // post- and pre-index
    (0x3c00_0400, 0xc0c0_0000 | 0x001f_f800 | N | D),
    (0x2800_0000, SF | 0x01ff_8000 | RA | N | D), // pairs
    (0x6940_0000, 0x003f_8000 | RA | N | D),
    (0x2c00_0000, SF | Q | 0x01ff_8000 | RA | N | D),
    (0x0c00_7000, Q | 0x0040_0c00 | N | D), // LD1, ST1
    (0x0c00_a000, Q | 0x0040_0c00 | N | D),
    (0x0c00_2000, Q | 0x0040_0c00 | N | D),
    (0x0c80_6000, Q | 0x0040_0c00 | M | N | D),
    (0x0d00_0000, Q | 0x0040_1c00 | N | D), // one lane
    (0x0d80_4000, Q | 0x0040_1800 | M | N | D),
    (0x0d00_8000, Q | 0x0040_1000 | N | D),
    (0x0d00_8400, Q | 0x0040_0000 | N | D),
    (0x0d40_c000, Q | 0x0000_0c00 | N | D),          // LD1R
    (0x3820_0000, 0xc0c0_0000 | M | 0x3000 | N | D), // LDADD to LDSET
    (0x3820_8000, 0xc0c0_0000 | M | N | D),          // SWP
    (0x38bf_c000, 0xc000_0000 | N | D),              // LDAPR
    (0x089f_fc00, 0xc040_0000 | N | D),              // LDAR, STLR
    (0x08a0_7c00, 0xc040_8000 | M | N | D),          // CAS
    (0x085f_7c00, 0xc000_8000 | N | D),              // LDXR
    (0x0800_7c00, 0xc000_8000 | M | N | D),          // STXR
];

const CODE: u64 = 0x10_0000;
const BUF: u64 = 0x40_0000;
const BUF_LEN: usize = 4 * 4096;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn value(&mut self) -> u64 {
        match self.below(10) {
            0 => 0,
            1 => u64::MAX,
            2 => 1 << self.below(64),
            3 => i64::MIN as u64 >> (32 * self.below(2)),
            4 => self.below(100),
            5 => self.below(100).wrapping_neg(),
            6 => self.next() as u32 as u64,
            _ => self.next(),
        }
    }
    fn vector(&mut self) -> [u64; 2] {
        let kind = self.below(6);
        std::array::from_fn(|_| match kind {
            0 => (self.below(2000) as f64 / 8.0 - 100.0).to_bits(),
            1 => {
                let a = (self.below(2000) as f32 / 8.0 - 100.0).to_bits() as u64;
                let b = (self.next() as i32 as f32 / 3.0).to_bits() as u64;
                a | b << 32
            }
            2 => ((self.next() as i64 >> self.below(40)) as f64 / 7.0).to_bits(),
            3 => self.value(),
            _ => self.next(),
        })
    }
}

/// The instructions of case i of a group.
fn code(rng: &mut Rng, group: usize) -> Vec<u32> {
    let pick = |rng: &mut Rng, t: &[Template]| loop {
        let (value, free) = t[rng.below(t.len() as u64) as usize];
        let mut w = value | rng.next() as u32 & free;
        if rng.below(3) == 0 && w >> 25 & 7 != 2 {
            // Often the same register twice.
            w = w & !0x1f_0000 & !free | value | w & free;
            if free & 0x3ff == 0x3ff {
                w = w & !31 | w >> 5 & 31;
            }
        }
        if allowed(w) {
            return w;
        }
    };
    match group {
        0 => vec![pick(rng, INTEGER)],
        1 => vec![pick(rng, FP)],
        2 => vec![pick(rng, VECTOR)],
        3 => vec![pick(rng, MEMORY)],
        4 => vec![pick(rng, BRANCHES)],
        // Runs of instructions, for what is carried from one to the next.
        5 => (0..12)
            .map(|_| {
                let branch = rng.below(6) == 0;
                pick(rng, if branch { BRANCHES } else { INTEGER })
            })
            .collect(),
        _ => (0..8)
            .map(|_| {
                let t = [INTEGER, INTEGER, FP, VECTOR, MEMORY, BRANCHES];
                let t = t[rng.below(6) as usize];
                pick(rng, t)
            })
            .collect(),
    }
}

/// Leaves out what the templates cover but A64 does not define, or only as unpredictable.
fn allowed(w: u32) -> bool {
    let (d, n, d2, m) = (w & 31, w >> 5 & 31, w >> 10 & 31, w >> 16 & 31);
    if w & 0xffa0_0c00 == 0x1e20_0800 {
        return w >> 12 & 15 <= 8;
    }
    if w & 0xffa0_7c00 == 0x1e20_4000 {
        let double = w >> 22 & 1;
        let op = w >> 15 & 63;
        return op < 4
            || op == 4 && double == 1
            || op == 5 && double == 0
            || (8..=15).contains(&op) && op != 13;
    }
    if w & 0x1f80_0000 == 0x1200_0000 {
        // Logical immediates need a zero bit.
        let (n, s) = (w >> 22 & 1, w >> 10 & 63);
        let len = 31 - (n << 6 | !s & 63).leading_zeros();
        return len > 0 && s & ((1 << len) - 1) != (1 << len) - 1;
    }
    if w & 0x9ff8_0c00 == 0x0f00_0400 && w >> 12 & 15 == 15 && w >> 29 & 3 == 1 {
        return false;
    }
    if w & 0x3f20_0000 == 0x3800_0000 && w & 0x400 != 0 {
        // Write-back of the register loaded or stored
        return d != n
            && !(w >> 30 == 3 && w >> 23 & 1 == 1)
            && !(w >> 30 == 2 && w >> 22 & 3 == 3);
    }
    if w & 0x3a00_0000 == 0x2800_0000 {
        return w >> 30 != 3 && d != d2 && d != n && d2 != n;
    }
    if w & 0x3b00_0000 == 0x3900_0000
        || w & 0x3f20_0c00 == 0x3820_0800
        || w & 0x3f20_0c00 == 0x3800_0000
    {
        let (size, opc, v) = (w >> 30, w >> 22 & 3, w >> 26 & 1);
        return if v == 1 {
            opc < 2 || size == 0
        } else {
            !(size == 3 && opc >= 2) && !(size == 2 && opc == 3)
        };
    }
    if w & 0x3f60_7c00 == 0x0800_7c00 {
        return m != d && m != n; // STXR
    }
    if w & 0x3f20_0000 == 0x3c00_0000 {
        return w >> 22 & 3 < 2 || w >> 30 == 0;
    }
    true
}

struct Harness {
    st: Box<State>,
    jumps: Box<[[u64; 2]]>,
    arena: Arena,
    zero: Box<u32>,
    memory: Box<[u8]>,
    /// Every other case runs as code for one address only.
    only: bool,
}

impl Harness {
    fn new() -> Self {
        let jumps = no_jumps();
        Self {
            st: State::new(jumps.as_ptr()),
            jumps,
            arena: Arena::new().expect("this host cannot run the JIT"),
            zero: Box::new(0),
            memory: vec![0; BUF_LEN].into_boxed_slice(),
            only: false,
        }
    }

    /// Runs the code from random registers. None: not all of it is translated, or it left for
    /// the emulator.
    fn run(&mut self, code: &[u32], rng: &mut Rng) -> Option<String> {
        let st = &mut *self.st;
        st.x = std::array::from_fn(|_| rng.value());
        st.v = std::array::from_fn(|_| rng.vector());
        for b in self.memory.chunks_mut(8) {
            b.copy_from_slice(&rng.next().to_le_bytes());
        }
        for &w in code {
            if bits_25_27(w) {
                let align = 1 << rng.below(5);
                st.x[(w >> 16 & 31) as usize] = rng.below(64);
                st.x[(w >> 5 & 31) as usize] = BUF + 4096 + rng.below(8192 / align) * align;
            }
        }
        st.nzcv = backend::flags_in((rng.next() as u32) & 0xf000_0000);
        st.tpidr = rng.next();
        st.fpsr = 0;
        st.mxcsr[0] = MXCSR;
        st.irq = &*self.zero;
        st.counter = 1000;
        let size = 1 << (code[0] >> 30);
        let mask = !0 >> (64 - 8 * size);
        st.reserved = [st.x[code[0] as usize >> 5 & 31], rng.next() & mask];
        if rng.below(2) == 0 {
            let at = st.reserved[0].wrapping_sub(BUF) as usize;
            if let Some(b) = self.memory.get(at..at.wrapping_add(8)) {
                let v = u64::from_le_bytes(b.try_into().unwrap());
                st.reserved[1] = v & mask;
            }
        }
        let mut page = [SVC; 1024];
        page[256..256 + code.len()].copy_from_slice(code);
        let start = 1024;
        self.st.page = CODE;
        let past = start + 4 * code.len() as u64;
        self.only = !self.only;
        let only = self.only.then_some(CODE);
        let mut block = backend::translate(start, only, &page, 0)?;
        if self.arena.used > 100 << 20 {
            self.arena.used = 0;
        }
        let mut base = self.arena.place(&block.code);
        arena::writable(false);
        let mut at = base;
        arena::fpsr_in(&self.st);
        let end = loop {
            // SAFETY: the code was made for this state, and the TLB only names the buffer.
            unsafe { arena::enter(&mut *self.st, at) };
            let site = block.sites[self.st.site as usize];
            match site.kind {
                Kind::Miss { write, size } => {
                    let ea = self.st.ea;
                    let inside = (BUF..BUF + BUF_LEN as u64).contains(&ea);
                    if !inside || (ea & 4095) + size as u64 > 4096 {
                        return None;
                    }
                    let add = (self.memory.as_ptr() as u64).wrapping_sub(BUF);
                    let e = &mut self.st.tlb[(ea >> 12) as usize & ((1 << TLB_BITS) - 1)];
                    if write {
                        (e.write, e.write_add) = (tag(ea >> 12), add);
                    } else {
                        (e.read, e.read_add) = (tag(ea >> 12), add);
                    }
                    at = base + site.at;
                }
                Kind::Helper(w) => {
                    soft::run(&mut self.st, w);
                    at = base + site.at;
                }
                // A branch to one of the instructions goes on there, so that flags which only the
                // skipped ones would need are not looked at.
                Kind::Link if (start..past).contains(&site.pc) => {
                    block = backend::translate(site.pc, only, &page, 0)?;
                    base = self.arena.place(&block.code);
                    arena::writable(false);
                    at = base;
                }
                Kind::Link => break CODE.wrapping_add(site.pc),
                Kind::Lookup => break self.st.pc,
                Kind::Fallback if site.pc == past => break CODE + site.pc,
                Kind::Fallback | Kind::Budget => return None,
            }
        };
        arena::fpsr_out(&mut self.st);
        let st = &self.st;
        Some(format!(
            "{end:x} {} {:x} x {:x?} v {:x?} tp {:x} res {:x?} mem {:x} fpsr {:x}",
            st.counter,
            backend::flags_out(st.nzcv) >> 28,
            st.x,
            st.v,
            st.tpidr,
            st.reserved[0],
            hash(&self.memory),
            // Not UFC: x86 looks for an underflow after rounding, A64 before.
            (st.fpsr | fpsr_of(st.mxcsr[0])) & !8,
        ))
    }
}

fn bits_25_27(w: u32) -> bool {
    matches!(w >> 25 & 15, 0b0100 | 0b0110 | 0b1100 | 0b1110)
}

fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

/// Cases of each group.
const CASES: [usize; 7] = [12000, 6000, 14000, 8000, 1500, 9000, 9000];

/// Runs case i: its code and its result.
fn case(h: &mut Harness, group: usize, i: usize) -> (Vec<u32>, Option<String>) {
    let mut rng = Rng((group as u64) << 32 | i as u64);
    let code = code(&mut rng, group);
    let out = h.run(&code, &mut rng);
    (code, out)
}

fn path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/arm64-results.bin")
}

/// Writes the results this processor gives; only of use on A64.
#[test]
#[ignore]
#[cfg(target_arch = "aarch64")]
fn record() {
    let mut h = Harness::new();
    let mut out = Vec::new();
    for (group, &n) in CASES.iter().enumerate() {
        for i in 0..n {
            let r = case(&mut h, group, i).1;
            let r = r.map_or(0, |r| hash(r.as_bytes()) as u32 | 1);
            out.extend(r.to_le_bytes());
        }
    }
    std::fs::write(path(), out).unwrap();
}

/// Prints case POCKETBOX_CASE=group,number.
#[test]
#[ignore]
fn show() {
    let which = std::env::var("POCKETBOX_CASE").unwrap();
    let (g, i) = which.split_once(',').unwrap();
    let (code, out) = case(&mut Harness::new(), g.parse().unwrap(), i.parse().unwrap());
    println!(
        "{code:08x?}\n{}",
        out.unwrap_or("left".into()).replace(", ", "\n")
    );
}

#[test]
fn results_are_those_of_an_a64_processor() {
    let want = std::fs::read(path()).unwrap();
    let mut want = want
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()));
    let mut h = Harness::new();
    let mut wrong = Vec::new();
    let mut left = std::collections::BTreeMap::new();
    for (group, &n) in CASES.iter().enumerate() {
        let (mut same, mut skipped) = (0, 0);
        for i in 0..n {
            let want = want.next().unwrap();
            let (code, r) = case(&mut h, group, i);
            match r {
                Some(r) if want != 0 => {
                    if hash(r.as_bytes()) as u32 | 1 == want {
                        same += 1;
                    } else {
                        wrong.push((group, i, code));
                    }
                }
                None if want != 0 => {
                    skipped += 1;
                    if code.len() == 1 {
                        *left.entry(code[0] & 0xffe0_fc00).or_insert(0) += 1;
                    }
                }
                _ => skipped += 1,
            }
        }
        println!("group {group}: {same} the same, {skipped} left to the emulator");
        assert!(same * 2 > n, "group {group}: too few cases ran");
    }
    let mut left: Vec<_> = left.into_iter().map(|(w, n)| (n, w)).collect();
    left.sort_unstable_by(|a, b| b.cmp(a));
    println!("left most: {:08x?}", &left[..left.len().min(24)]);
    for (g, i, code) in wrong.iter().take(60) {
        println!("wrong: {g},{i} {code:08x?}");
    }
    assert!(wrong.is_empty(), "{} wrong", wrong.len());
}

/// Words of the arena that this processor did not know, which the handler skipped.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
static UNDEFINED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
extern "C" fn skip_undefined(_: i32, _: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // SAFETY: what the system hands to a handler with SA_SIGINFO. The signal comes from the
    // arena, so that this thread is in no call the handler could disturb.
    unsafe {
        let state = &mut (*(*context.cast::<libc::ucontext_t>()).uc_mcontext).__ss;
        UNDEFINED.lock().unwrap().push(*(state.__pc as *const u32));
        state.__pc += 4;
    }
}

/// Runs an eighth of all instructions but branches. Bits 0 to 9 hold registers, mostly.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn copy_and_run(part: u32) {
    let mut rng = Rng(part as u64);
    let mut h = Harness::new();
    for top in (part..1 << 22).step_by(8) {
        if matches!(top >> 15 & 15, 0..=3 | 10 | 11) {
            continue;
        }
        let w = top << 10 | rng.next() as u32 & 0x3ff;
        let mut page = [SVC; 1024];
        page[0] = w;
        // Most are not translated, which is quicker to find out than to run.
        if backend::translate(0, None, &page, 0).is_some() {
            h.run(&[w], &mut rng);
        }
    }
}

/// A guest chooses the instructions. One that is copied although the processor does not define
/// it would end this process, not the guest's.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn copied_instructions_are_defined() {
    // SAFETY: the handler has the form that SA_SIGINFO asks for.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = skip_undefined as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO;
        libc::sigaction(libc::SIGILL, &action, std::ptr::null_mut());
    }
    std::thread::scope(|s| {
        for part in 0..8 {
            s.spawn(move || copy_and_run(part));
        }
    });
    let found = UNDEFINED.lock().unwrap();
    assert!(
        found.is_empty(),
        "{} undefined, as {:08x}",
        found.len(),
        found[0]
    );
}

#[test]
fn a_jump_looks_in_both_places_of_its_slot() {
    const RET: u32 = 0xd65f_03c0;
    const THERE: usize = 100;
    let mut h = Harness::new();
    let page = |w| std::array::from_fn(|_| w);
    let from = backend::translate(0, None, &page(RET), 0).unwrap();
    let from = h.arena.place(&from.code);
    let mut rng = Rng(1);
    let some = (0..200).map(|_| rng.next() & 0xffff_ffff_fffc);
    // The last is of the last slot.
    for to in some.chain([4, (1 << (JUMP_BITS + 2)) - 4]) {
        let block = backend::translate(to & 0xfff, None, &page(RET), THERE).unwrap();
        let code = h.arena.place(&block.code) as u64;
        arena::writable(false);
        let slot = jump_slot(to);
        let other = [to ^ 1 << 40, 0];
        for (places, found) in [
            ([[to, code], other], true),
            ([other, [to, code]], true),
            ([other, other], false),
        ] {
            h.jumps[slot..slot + 2].copy_from_slice(&places);
            h.st.jumps = h.jumps.as_ptr();
            h.st.irq = &*h.zero;
            h.st.counter = 1000;
            h.st.x[30] = to;
            // The one jumped to finds nothing at the address it returns to, which is its own.
            if found {
                h.st.counter = 1;
            }
            // SAFETY: the code was made for this state and reads no memory of the guest.
            unsafe { arena::enter(&mut *h.st, from) };
            assert_eq!(h.st.site as usize >= THERE, found, "{to:x}");
            if found {
                assert_eq!(h.st.page, to & !0xfff);
            } else {
                assert_eq!(h.st.pc, to);
            }
        }
        h.jumps[slot..slot + 2].fill([NONE, 0]);
    }
}

/// The guest's memory with one task: what `Direct::run` reads and writes.
struct Task {
    direct: Direct,
    memory: Vec<u64>,
}

impl Task {
    const CPU: u64 = 0x1000;
    const REGS: u64 = 0x2000;
    const TABLES: u64 = 0x10_0000;
    const PAGE: u64 = 0x20_0000;

    fn new(code: &[u32]) -> Self {
        let mut direct = Direct::new().expect("this host cannot run the JIT");
        direct.hv = None;
        let len = patch::CODE_EPOCH + 4096;
        let mut t = Self {
            direct,
            memory: vec![0; len.div_ceil(8)],
        };
        t.mem().w64(Self::CPU + CPU_PGD, Self::TABLES);
        for (i, &w) in code.iter().enumerate() {
            t.mem().w32(Self::PAGE + 4 * i as u64, w);
        }
        t
    }

    fn mem(&mut self) -> Mem {
        Mem {
            base: self.memory.as_mut_ptr().cast(),
            len: 8 * self.memory.len(),
            phys_base: 0,
            pgd: Self::TABLES,
        }
    }

    /// Maps the page of the code at va, and nothing else.
    fn map(&mut self, va: u64) {
        let mem = self.mem();
        for i in 0..4 * 512 {
            mem.w64(Self::TABLES + 8 * i, 0);
        }
        for level in 0..4 {
            let at = Self::TABLES + 4096 * level + (va >> (39 - 9 * level) & 511) * 8;
            let (to, bits) = if level < 3 {
                (Self::TABLES + 4096 * (level + 1), 1)
            } else {
                (Self::PAGE, 1 | PTE_R | PTE_X)
            };
            mem.w64(at, to >> 12 << 10 | bits);
        }
        self.direct.flush(0, NONE);
    }

    /// Runs from pc to the first instruction for the emulator, and returns the registers.
    fn run(&mut self, pc: u64) -> ([u64; 32], u64) {
        let mem = self.mem();
        mem.w64(Self::CPU + CPU_BUDGET, 1000);
        mem.w64(Self::REGS + REGS_PC, pc);
        // SAFETY: the memory is this task's, and stays.
        unsafe {
            self.direct
                .run(mem.base, mem.len, Self::CPU, Self::REGS, None)
        };
        self.direct.rest = 0;
        (
            std::array::from_fn(|i| mem.r64(Self::REGS + 8 * i as u64)),
            mem.r64(Self::REGS + REGS_PC),
        )
    }
}

#[test]
fn guest_x28_survives_tlb_misses_and_a_denied_store() {
    let mut t = Task::new(&[
        0x1000_001c, // adr x28, .
        0xf940_0b81, // ldr x1, [x28, #16]
        0xf900_0b81, // str x1, [x28, #16] (read-only page)
        SVC,
        0x1234_5678,
        0x89ab_cdef,
    ]);
    let va = 0x5555_0000;
    t.map(va);
    let (regs, pc) = t.run(va);
    assert_eq!(regs[28], va);
    assert_eq!(regs[1], 0x89ab_cdef_1234_5678);
    assert_eq!(pc, va + 8);
}

#[test]
fn code_runs_at_all_its_addresses() {
    let mut t = Task::new(&[
        0x1000_0000, // adr x0, .
        0xb0ff_ffe1, // adrp x1, .-0x3000
        0x9100_4022, // add x2, x1, #16
        0xd07f_ffe3, // adrp x3, .+0xffffe000
        0x5800_00c4, // ldr x4, .+24
        0x9400_0002, // bl .+8
        SVC,         //
        0xaa1e_03e5, // mov x5, x30
        0xd65f_03c0, // ret
        0,           //
        0x89ab_cdef, // the literal
        0x0123_4567, //
    ]);
    let (a, b, c) = (0x5555_5555_6000, 0x7fff_0000_0000, 0x1_2345_6000);
    let mut blocks = Vec::new();
    // After c was busy once more than it takes, so that it gets code of its own.
    for (va, busy) in [
        (a, 0),
        (b, 0),
        (c, 0),
        (a, 0),
        (c, BUSY + 1),
        (b, 0),
        (a, 0),
    ] {
        t.map(va);
        for _ in 0..busy {
            t.run(va);
            t.direct.time_up(va);
        }
        let (x, pc) = t.run(va);
        assert_eq!(pc, va + 24);
        assert_eq!(x[0], va);
        assert_eq!(x[1], va.wrapping_sub(0x3000));
        assert_eq!(x[2], va.wrapping_sub(0x3000) + 16);
        assert_eq!(x[3], va.wrapping_add(0xffff_e000));
        assert_eq!(x[4], 0x0123_4567_89ab_cdef);
        assert_eq!((x[5], x[30]), (va + 24, va + 24));
        blocks.push(t.direct.stats.blocks);
    }
    // Once for the first address, once for all others, and once for the busy one.
    let n = blocks[0];
    assert_eq!(blocks, [1, 2, 2, 2, 3, 3, 3].map(|i| i * n));
    // Other code there is not taken for what was.
    t.mem().w32(Task::PAGE, 0xd280_00e0); // mov x0, #7
    t.map(0x5555_5555_6000);
    assert_eq!(t.run(0x5555_5555_6000).0[0], 7);
}

#[test]
fn only_system_calls_set_the_clock() {
    let mut t = Task::new(&[]);
    t.mem().w64(Task::REGS + 64, 112); // clock_settime
    let mem = t.mem();
    // Budget, a fault, an interrupt; then the system call.
    for (event, adjusted) in [
        (EV_BUDGET, false),
        (2, false),
        (6, false),
        (EV_SYSCALL, true),
    ] {
        t.direct.unseen = Task::REGS;
        // SAFETY: as in `Task::run`.
        unsafe { t.direct.after(mem.base, mem.len, Task::CPU, event) };
        assert_eq!(clock::adjusted(), adjusted, "event {event}");
    }
}

//! Which SIMD and floating-point instructions the arm64 translator copies for the host.
//!
//! Only what every supported host defines: one it does not would end the whole process with
//! SIGILL. Anything else is left to the emulator, which gives the signal to the guest. The test
//! `copied_instructions_are_defined` compares this with the processor.

fn bits(w: u32, hi: u32, lo: u32) -> u32 {
    w >> lo & ((1 << (hi - lo + 1)) - 1)
}

pub fn known(w: u32) -> bool {
    match (w >> 31, bits(w, 30, 29), bits(w, 28, 24)) {
        (_, 0, 0b11110) => scalar_fp(w),
        // FMADD and its kin
        (0, 0, 0b11111) => bits(w, 23, 22) != 2,
        (0, _, 0b01110) => vector(w),
        (0, _, 0b01111) => vector_immediate(w),
        (0, 2 | 3, 0b11110) => scalar(w),
        (0, 2 | 3, 0b11111) => scalar_immediate(w),
        (1, 2, 0b01110) => sha(w),
        _ => false,
    }
}

/// SHA-512 and SHA-3. Not SM3 and SM4 beside them, which the host may lack.
fn sha(w: u32) -> bool {
    match w >> 21 {
        0x670 | 0x671 => w >> 15 & 1 == 0,
        0x674 => true,
        0x673 => matches!(bits(w, 15, 10), 0b100000..=0b100011),
        _ => w & 0xffff_fc00 == 0xCEC0_8000,
    }
}

fn scalar_fp(w: u32) -> bool {
    let (sf, kind) = (w >> 31, bits(w, 23, 22));
    let (mode, op) = (bits(w, 20, 19), bits(w, 18, 16));
    if bits(w, 21, 21) == 0 {
        // Fixed point
        return kind != 2
            && (sf == 1 || w >> 15 & 1 == 1)
            && matches!((mode, op), (3, 0 | 1) | (0, 2 | 3));
    }
    if bits(w, 15, 10) == 0 {
        return match (mode, op) {
            (1, 6 | 7) => sf == 1 && kind == 2,
            _ if kind == 2 => false,
            (_, 0 | 1) | (0, 2..=5) => true,
            (0, 6 | 7) => kind == 3 || kind == sf,
            (3, 6) => sf == 0 && kind == 1, // FJCVTZS
            _ => false,
        };
    }
    if sf == 1 || kind == 2 {
        return false;
    }
    match bits(w, 11, 10) {
        1 | 3 => true, // FCCMP, FCSEL
        2 => bits(w, 15, 12) <= 8,
        _ if w >> 12 & 1 == 1 => bits(w, 9, 5) == 0, // FMOV (immediate)
        _ if w >> 13 & 1 == 1 => {
            // FCMP
            bits(w, 15, 14) == 0 && w & 7 == 0 && (w & 8 == 0 || bits(w, 20, 16) == 0)
        }
        _ if w >> 14 & 1 == 1 => match bits(w, 20, 15) {
            0..=3 | 8..=12 | 14 | 15 => true,
            4 => kind != 0,
            5 => kind != 1,
            7 => kind != 3,
            16..=19 => kind != 3, // FRINT32Z and its kin
            _ => false,
        },
        _ => false,
    }
}

/// FP comparisons, conversions and the like of one register: `high` is bit 23.
fn fp_misc(u: bool, high: bool, op: u32) -> bool {
    match op {
        0x0c | 0x0d | 0x0f => high,
        0x0e => high && !u,
        0x18 => !(high && u),
        0x19..=0x1b | 0x1d => true,
        0x1c => !high,
        0x1f => high && u,
        _ => false,
    }
}

fn vector(w: u32) -> bool {
    let (q, u, size) = (w >> 30 & 1 == 1, w >> 29 & 1 == 1, bits(w, 23, 22));
    let high = size & 2 != 0;
    // Not one element of 64 bits
    let full = size != 3 || q;
    let doubles = size & 1 == 0 || q;
    let middle = size == 1 || size == 2;
    if bits(w, 21, 21) == 0 {
        if w >> 15 & 1 == 1 {
            // SQRDMLAH, SQRDMLSH, SDOT, UDOT, FCMLA, FCADD
            return w >> 10 & 1 == 1
                && match bits(w, 14, 11) {
                    0 | 1 => u && middle,
                    2 => size == 2,
                    8..=12 | 14 => u && size != 0 && full,
                    _ => false,
                };
        }
        if w >> 10 & 1 == 1 {
            if size == 0 {
                let log = bits(w, 20, 16).trailing_zeros();
                return log < 4
                    && match (u, bits(w, 14, 11)) {
                        (true, _) => q,
                        (_, 0 | 1) => log < 3 || q,
                        (_, 3) => q,
                        (_, 5) => log < 2 + q as u32,
                        (_, 7) => (log == 3) == q,
                        _ => false,
                    };
            }
            // Half precision
            return size & 1 == 1
                && w >> 14 & 1 == 0
                && match (u, high, bits(w, 13, 11)) {
                    (false, false, op) => op != 5,
                    (false, true, op) => matches!(op, 0..=2 | 6 | 7),
                    (true, false, op) => op != 1,
                    (true, true, op) => matches!(op, 0 | 2 | 4..=6),
                };
        }
        return if u {
            size == 0 && (q || w >> 14 & 1 == 0) // EXT
        } else if w >> 11 & 1 == 1 {
            bits(w, 13, 12) != 0 && full // UZP1 and its kin
        } else {
            size == 0 // TBL, TBX
        };
    }
    if w >> 10 & 1 == 1 {
        return match bits(w, 15, 11) {
            0 | 2 | 4 | 0x0c..=0x0f | 0x12 | 0x14 | 0x15 => size != 3,
            1 | 5..=0x0b | 0x10 | 0x11 => full,
            3 => true,
            0x13 => size == 0 || size != 3 && !u,
            0x16 => middle,
            0x17 => !u && full,
            0x19 if u => size & 1 == 0, // FMLAL2, FMLSL2
            0x1d if !u => size & 1 == 0,
            0x1b => !high && doubles,
            0x1c => (u || !high) && doubles,
            0x1f => !(u && high) && doubles,
            _ => doubles,
        };
    }
    if w >> 11 & 1 == 0 {
        return match bits(w, 15, 12) {
            0..=8 | 10 | 12 => size != 3,
            9 | 11 | 13 => !u && middle,
            14 => !u && (size == 0 || size == 3),
            _ => false,
        };
    }
    let op = bits(w, 16, 12);
    match bits(w, 20, 17) {
        0 => match op {
            0 => size < if u { 2 } else { 3 },
            1 => !u && size == 0,
            2 | 4 | 6 | 0x12 | 0x14 => size != 3,
            3 | 7..=9 | 0x0b => full,
            5 => size == 0 || u && size == 1,
            0x0a => !u && full,
            0x13 => u && size != 3,
            0x16 => !high && (!u || size == 1),
            0x17 => !high && !u,
            0x1c if high => size == 2,
            0x1e => !high && doubles,
            0x1f if !high => doubles,
            _ => fp_misc(u, high, op) && doubles,
        },
        0b0100 => w & 0xffff_cc00 == 0x4e28_4800, // AES
        0b1000 => match op {
            3 | 0x0a | 0x1a => size < 2 || size == 2 && q,
            0x1b => !u && (size < 2 || size == 2 && q),
            0x0c | 0x0f => size & 1 == 0 && (!u || q),
            _ => false,
        },
        0b1100 => size & 1 == 1 && fp_misc(u, high, op),
        _ => false,
    }
}

fn vector_immediate(w: u32) -> bool {
    let (q, u, size) = (w >> 30 & 1 == 1, w >> 29 & 1 == 1, bits(w, 23, 22));
    let middle = size == 1 || size == 2;
    if w >> 10 & 1 == 1 {
        let log = bits(w, 22, 19);
        if w >> 23 & 1 == 1 {
            return false;
        }
        if log == 0 {
            // MOVI and its kin
            let all = bits(w, 15, 12) == 15;
            return if w >> 11 & 1 == 1 {
                all && !u
            } else {
                !(all && u) || q
            };
        }
        let log = log.ilog2();
        let full = log < 3 || q;
        return match bits(w, 15, 11) {
            0 | 2 | 4 | 6 | 0x0a | 0x0e => full,
            8 | 0x0c => u && full,
            0x10..=0x14 => log < 3,
            0x1c | 0x1f => log > 0 && full,
            _ => false,
        };
    }
    let double = size == 3 && q && w >> 21 & 1 == 0;
    match (u, bits(w, 15, 12)) {
        (false, 0 | 4) => size == 2, // FMLAL, FMLSL
        (true, 8 | 12) => size == 2,
        (true, 0 | 4) | (false, 8) => middle,
        (_, 2 | 6 | 10) => middle,
        (false, 3 | 7 | 11 | 12 | 13) | (true, 13 | 15) => middle,
        (_, 14) => size == 2,
        (false, 1 | 5) | (_, 9) => size == 0 || size == 2 || double,
        // FCMLA
        (true, 1 | 3 | 5 | 7) => {
            size == 1 && (q || w >> 11 & 1 == 0) || size == 2 && q && w >> 21 & 1 == 0
        }
        _ => false,
    }
}

/// The scalar forms of vector instructions.
fn scalar(w: u32) -> bool {
    let (u, size) = (w >> 29 & 1 == 1, bits(w, 23, 22));
    let high = size & 2 != 0;
    let middle = size == 1 || size == 2;
    if bits(w, 21, 21) == 0 {
        if w >> 15 & 1 == 1 {
            return u && middle && w >> 10 & 1 == 1 && bits(w, 14, 11) < 2;
        }
        if w >> 10 & 1 == 1 {
            if size == 0 {
                // DUP (element)
                return !u && bits(w, 14, 11) == 0 && bits(w, 19, 16) != 0;
            }
            return size & 1 == 1
                && w >> 14 & 1 == 0
                && matches!(
                    (u, high, bits(w, 13, 11)),
                    (false, false, 3 | 4 | 7)
                        | (false, true, 7)
                        | (true, _, 4 | 5)
                        | (true, true, 2)
                );
        }
        // SHA-1, SHA-256
        return !u && size == 0 && w >> 11 & 1 == 0 && bits(w, 14, 12) < 7;
    }
    if w >> 10 & 1 == 1 {
        return match bits(w, 15, 11) {
            1 | 5 | 9 | 0x0b => true,
            6..=8 | 0x0a | 0x10 | 0x11 => size == 3,
            0x16 => middle,
            0x1a => u && high,
            0x1b => !u && !high,
            0x1c => u || !high,
            0x1d => u,
            0x1f => !u,
            _ => false,
        };
    }
    let op = bits(w, 16, 12);
    if w >> 11 & 1 == 0 {
        return !u && middle && matches!(bits(w, 15, 12), 9 | 11 | 13);
    }
    let fp = |op| match op {
        0x0c | 0x0d => high,
        0x0e => high && !u,
        0x1a | 0x1b | 0x1d => true,
        0x1c => !high,
        0x1f => high && !u,
        _ => false,
    };
    match bits(w, 20, 17) {
        0 => match op {
            3 | 7 => true,
            8 | 9 | 0x0b => size == 3,
            0x0a => !u && size == 3,
            0x12 => u && size != 3,
            0x14 => size != 3,
            0x16 => u && size == 1,
            _ => fp(op),
        },
        0b0100 => !u && size == 0 && op < 3, // SHA-1, SHA-256
        0b1000 => match op {
            0x1b => !u && size == 3,
            0x0c | 0x0f => u || size & 1 == 0,
            0x0d => !high && (u || size == 0),
            _ => false,
        },
        0b1100 => size & 1 == 1 && fp(op),
        _ => false,
    }
}

fn scalar_immediate(w: u32) -> bool {
    let (u, size) = (w >> 29 & 1 == 1, bits(w, 23, 22));
    let middle = size == 1 || size == 2;
    if w >> 10 & 1 == 1 {
        let log = bits(w, 22, 19);
        if w >> 23 & 1 == 1 || log == 0 {
            return false;
        }
        let log = log.ilog2();
        return match bits(w, 15, 11) {
            0 | 2 | 4 | 6 | 0x0a => log == 3,
            8 => u && log == 3,
            0x0c => u,
            0x0e => true,
            0x10 | 0x11 => u && log < 3,
            0x12 | 0x13 => log < 3,
            0x1c | 0x1f => log > 0,
            _ => false,
        };
    }
    match (u, bits(w, 15, 12)) {
        (false, 3 | 7 | 11 | 12 | 13) | (true, 13 | 15) => middle,
        (false, 1 | 5) | (_, 9) => size == 0 || size == 2 || size == 3 && w >> 21 & 1 == 0,
        _ => false,
    }
}

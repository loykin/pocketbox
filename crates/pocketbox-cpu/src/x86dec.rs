//! Experiment: takes x86-64 instructions apart, as far as the translator needs it.

pub const CF: u8 = 1;
pub const PF: u8 = 2;
pub const AF: u8 = 4;
pub const ZF: u8 = 8;
pub const SF: u8 = 16;
pub const OF: u8 = 32;
pub const ALL: u8 = 63;

#[derive(Clone, Copy, Default, Debug)]
pub struct Insn {
    pub len: u8,
    pub lock: bool,
    /// F2 or F3, the last one
    pub rep: u8,
    pub osz: bool,
    pub asz: bool,
    /// 0x64 or 0x65
    pub seg: u8,
    pub rex: u8,
    pub vex: bool,
    pub vvvv: u8,
    pub l: bool,
    /// 0: one byte, 1: 0F, 2: 0F38, 3: 0F3A
    pub map: u8,
    pub op: u8,
    pub has_modrm: bool,
    pub modrm: u8,
    pub sib: u8,
    pub disp: i32,
    pub imm: i64,
    pub imm_len: u8,
}

impl Insn {
    pub fn w(&self) -> bool {
        self.rex & 8 != 0
    }
    pub fn is_reg(&self) -> bool {
        self.modrm >> 6 == 3
    }
    pub fn digit(&self) -> u8 {
        self.modrm >> 3 & 7
    }
    pub fn reg(&self) -> u8 {
        self.digit() | (self.rex & 4) << 1
    }
    pub fn rm(&self) -> u8 {
        self.modrm & 7 | (self.rex & 1) << 3
    }
    /// (base, index, scale) of a memory operand; the base 0xff is none, 0xfe is rip.
    pub fn address(&self) -> (u8, u8, u8) {
        let rm = self.modrm & 7;
        if rm == 4 {
            let index = self.sib >> 3 & 7 | (self.rex & 2) << 2;
            let base = if self.sib & 7 == 5 && self.modrm >> 6 == 0 {
                0xff
            } else {
                self.sib & 7 | (self.rex & 1) << 3
            };
            (base, if index == 4 { 0xff } else { index }, self.sib >> 6)
        } else if rm == 5 && self.modrm >> 6 == 0 {
            (0xfe, 0xff, 0)
        } else {
            (self.rm(), 0xff, 0)
        }
    }
    /// The size of a general operand that is not a byte.
    pub fn size(&self) -> u32 {
        if self.w() {
            8
        } else if self.osz {
            2
        } else {
            4
        }
    }
}

/// None: too short, or not known here.
pub fn decode(b: &[u8]) -> Option<Insn> {
    let mut i = Insn::default();
    let mut at = 0;
    let next = |at: &mut usize| {
        let v = *b.get(*at)?;
        *at += 1;
        (*at <= 15).then_some(v)
    };
    let mut c = next(&mut at)?;
    loop {
        match c {
            0x66 => i.osz = true,
            0x67 => i.asz = true,
            0xf0 => i.lock = true,
            0xf2 | 0xf3 => i.rep = c,
            0x64 | 0x65 => i.seg = c,
            0x26 | 0x2e | 0x36 | 0x3e => {}
            _ => break,
        }
        c = next(&mut at)?;
    }
    if c & 0xf0 == 0x40 {
        i.rex = c;
        c = next(&mut at)?;
    }
    if c == 0xc5 || c == 0xc4 {
        if i.rex != 0 || i.osz || i.rep != 0 || i.lock {
            return Option::None;
        }
        i.vex = true;
        let p = next(&mut at)?;
        let last = if c == 0xc5 {
            i.rex = 0x40 | (!p >> 7 & 1) << 2;
            i.map = 1;
            p
        } else {
            let q = next(&mut at)?;
            i.rex = 0x40 | (!p >> 7 & 1) << 2 | (!p >> 6 & 1) << 1 | !p >> 5 & 1 | (q >> 7) << 3;
            i.map = p & 31;
            if !(1..=3).contains(&i.map) {
                return Option::None;
            }
            q
        };
        i.vvvv = !last >> 3 & 15;
        i.l = last & 4 != 0;
        match last & 3 {
            1 => i.osz = true,
            2 => i.rep = 0xf3,
            3 => i.rep = 0xf2,
            _ => {}
        }
        c = next(&mut at)?;
    } else if c == 0x0f {
        i.map = 1;
        c = next(&mut at)?;
        if c == 0x38 || c == 0x3a {
            i.map = if c == 0x38 { 2 } else { 3 };
            c = next(&mut at)?;
        }
    }
    i.op = c;
    let z = if i.osz && !i.w() { 2 } else { 4 };
    let (modrm, imm) = match i.map {
        0 => match c {
            0x00..=0x3f => match c & 7 {
                0..=3 => (true, 0),
                4 => (false, 1),
                5 => (false, z),
                _ => return Option::None,
            },
            0x50..=0x5f => (false, 0),
            0x63 => (true, 0),
            0x68 => (false, z),
            0x69 => (true, z),
            0x6a => (false, 1),
            0x6b => (true, 1),
            0x70..=0x7f => (false, 1),
            0x80 | 0x83 => (true, 1),
            0x81 => (true, z),
            0x84..=0x8f => (true, 0),
            0x90..=0x99 | 0x9b..=0x9f => (false, 0),
            0xa0..=0xa3 => (false, 8),
            0xa4..=0xa7 | 0xaa..=0xaf => (false, 0),
            0xa8 => (false, 1),
            0xa9 => (false, z),
            0xb0..=0xb7 => (false, 1),
            0xb8..=0xbf => (false, if i.w() { 8 } else { z }),
            0xc0 | 0xc1 | 0xc6 => (true, 1),
            0xc7 => (true, z),
            0xc2 => (false, 2),
            0xc3 | 0xc9 | 0xcc => (false, 0),
            0xcd => (false, 1),
            0xd0..=0xd3 | 0xd8..=0xdf => (true, 0),
            0xe0..=0xe3 | 0xeb => (false, 1),
            0xe8 | 0xe9 => (false, 4),
            0xf4 | 0xf5 | 0xf8..=0xfd => (false, 0),
            0xf6 | 0xf7 | 0xfe | 0xff => (true, 0),
            _ => return Option::None,
        },
        1 => match c {
            0x05 | 0x0b | 0x31 | 0x77 | 0xa2 | 0xc8..=0xcf => (false, 0),
            0x80..=0x8f => (false, 4),
            0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6 => (true, 1),
            0x01 | 0x0d | 0x10..=0x1f | 0x28..=0x2f | 0x40..=0x6f | 0x74..=0x7f => (true, 0),
            0x90..=0x9f | 0xa3 | 0xa5 | 0xab | 0xad..=0xb9 | 0xbb..=0xc1 | 0xc3 | 0xc7 => (true, 0),
            0xd0..=0xfe => (true, 0),
            _ => return Option::None,
        },
        2 => (true, 0),
        _ => (true, 1),
    };
    let mut imm = imm;
    i.has_modrm = modrm;
    if modrm {
        i.modrm = next(&mut at)?;
        if i.map == 0 && c & 0xfe == 0xf6 && i.digit() < 2 {
            imm = if c == 0xf6 { 1 } else { z };
        }
        if !i.is_reg() {
            let rm = i.modrm & 7;
            if rm == 4 {
                i.sib = next(&mut at)?;
            }
            let long =
                i.modrm >> 6 == 2 || i.modrm >> 6 == 0 && (rm == 5 || rm == 4 && i.sib & 7 == 5);
            if long {
                let mut v = 0;
                for k in 0..4 {
                    v |= (next(&mut at)? as u32) << (8 * k);
                }
                i.disp = v as i32;
            } else if i.modrm >> 6 == 1 {
                i.disp = next(&mut at)? as i8 as i32;
            }
        }
    }
    let mut v = 0u64;
    for k in 0..imm {
        v |= (next(&mut at)? as u64) << (8 * k);
    }
    i.imm_len = imm as u8;
    let up = 64 - 8 * imm as u32;
    i.imm = if imm == 0 { 0 } else { (v << up) as i64 >> up };
    i.len = at as u8;
    Some(i)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The emulator's
    Other,
    /// As it is but for the operands
    Plain,
    Nothing,
    Lea,
    Push,
    PushImm,
    PushMem,
    Pop,
    Leave,
    Call,
    CallInd,
    Ret,
    Jump,
    JumpInd,
    Cond,
    /// jrcxz, loop
    Count,
    Div,
    MovImm,
    Swap,
    Xchg,
    Str,
    Std,
    Cld,
    Rdtsc,
    Syscall,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    None,
    Read,
    Write,
}

/// What an instruction does, to the extent it matters.
#[derive(Clone, Copy, Debug)]
pub struct What {
    pub kind: Kind,
    /// Of the memory operand; more than it is does no harm.
    pub access: Access,
    pub size: u32,
    /// Which operands are general registers
    pub reg: bool,
    pub rm: bool,
    pub v: bool,
    /// Whether a general register among them may be written
    pub reg_out: bool,
    pub rm_out: bool,
    pub byte_reg: bool,
    pub byte_rm: bool,
    pub reads: u8,
    pub writes: u8,
}

const OTHER: What = What {
    kind: Kind::Other,
    access: Access::None,
    size: 0,
    reg: false,
    rm: false,
    v: false,
    reg_out: false,
    rm_out: false,
    byte_reg: false,
    byte_rm: false,
    reads: ALL,
    writes: 0,
};

pub fn condition(cc: u8) -> u8 {
    match cc >> 1 & 7 {
        0 => OF,
        1 => CF,
        2 => ZF,
        3 => CF | ZF,
        4 => SF,
        5 => PF,
        6 => SF | OF,
        _ => SF | OF | ZF,
    }
}

pub fn what(i: &Insn, sha: bool) -> What {
    let w = describe(i, sha).unwrap_or(OTHER);
    let mem = i.has_modrm && !i.is_reg();
    if w.kind == Kind::Other
        || mem && i.asz
        || i.lock && (!mem || w.access != Access::Write)
        // ah, ch, dh, bh cannot be named beside our registers
        || mem && w.byte_reg && i.rex == 0 && i.digit() >= 4 && !(i.map == 0 && matches!(i.op, 0x88 | 0x8a))
    {
        return OTHER;
    }
    w
}

fn describe(i: &Insn, sha: bool) -> Option<What> {
    use Access::*;
    let none = What {
        kind: Kind::Plain,
        reads: 0,
        ..OTHER
    };
    let kind = |kind| What { kind, ..none };
    let op = i.op;
    let mem = i.has_modrm && !i.is_reg();
    if i.vex {
        return vex(i, none);
    }
    Some(match i.map {
        0 => {
            let byte = op & 1 == 0;
            let size = if byte { 1 } else { i.size() };
            // two operands, both general registers
            let two = What {
                size,
                reg: true,
                rm: true,
                byte_reg: byte,
                byte_rm: byte,
                writes: ALL,
                ..none
            };
            let one = What {
                size,
                rm: true,
                byte_rm: byte,
                writes: ALL,
                ..none
            };
            let alu = |n: u8| if n == 2 || n == 3 { CF } else { 0 };
            match op {
                0x00..=0x3f => {
                    let n = op >> 3;
                    let w = What {
                        reads: alu(n),
                        ..two
                    };
                    match op & 7 {
                        0 | 1 => What {
                            access: if n == 7 { Read } else { Write },
                            rm_out: n != 7,
                            ..w
                        },
                        2 | 3 => What {
                            access: Read,
                            reg_out: n != 7,
                            ..w
                        },
                        _ => What {
                            reads: alu(n),
                            writes: ALL,
                            ..none
                        },
                    }
                }
                0x50..=0x57 if !i.osz => kind(Kind::Push),
                0x58..=0x5f if !i.osz => kind(Kind::Pop),
                0x63 => What {
                    access: Read,
                    size: 4,
                    reg_out: true,
                    byte_reg: false,
                    byte_rm: false,
                    writes: 0,
                    ..two
                },
                0x68 | 0x6a if !i.osz => kind(Kind::PushImm),
                0x69 | 0x6b => What {
                    access: Read,
                    size: i.size(),
                    reg_out: true,
                    ..two
                },
                0x70..=0x7f => What {
                    reads: condition(op),
                    ..kind(Kind::Cond)
                },
                0x80 | 0x81 | 0x83 => {
                    let n = i.digit();
                    What {
                        access: if n == 7 { Read } else { Write },
                        rm_out: n != 7,
                        reads: alu(n),
                        ..one
                    }
                }
                0x84 | 0x85 => What {
                    access: Read,
                    ..two
                },
                0x86 | 0x87 => What {
                    access: Write,
                    reg_out: true,
                    rm_out: true,
                    writes: 0,
                    ..two
                },
                0x88 | 0x89 => What {
                    access: Write,
                    rm_out: true,
                    writes: 0,
                    ..two
                },
                0x8a | 0x8b => What {
                    access: Read,
                    reg_out: true,
                    writes: 0,
                    ..two
                },
                0x8d if mem => What {
                    reg: true,
                    reg_out: true,
                    ..kind(Kind::Lea)
                },
                0x90 if i.rex & 1 == 0 => {
                    if i.rep == 0xf3 {
                        none
                    } else {
                        kind(Kind::Nothing)
                    }
                }
                0x90..=0x97 => kind(Kind::Xchg),
                0x98 | 0x99 => none,
                0x9e => What {
                    writes: CF | PF | AF | ZF | SF,
                    ..none
                },
                0x9f => What {
                    reads: CF | PF | AF | ZF | SF,
                    ..none
                },
                0xa4 | 0xa5 | 0xaa | 0xab if i.seg == 0 && !i.asz && i.rep != 0xf2 => {
                    kind(Kind::Str)
                }
                0xa8 | 0xa9 => What {
                    writes: ALL,
                    ..none
                },
                0xb0..=0xbf => kind(Kind::MovImm),
                0xc0 | 0xc1 | 0xd0..=0xd3 => {
                    let n = i.digit();
                    let count = match op {
                        0xc0 | 0xc1 => i.imm as u8 & if i.w() { 63 } else { 31 },
                        0xd0 | 0xd1 => 1,
                        _ => 0,
                    };
                    What {
                        access: Write,
                        rm_out: true,
                        reads: if n == 2 || n == 3 { CF } else { 0 },
                        writes: match (count, n) {
                            (0, _) => 0,
                            (_, 0..=3) => 0,
                            _ => ALL,
                        },
                        ..one
                    }
                }
                0xc2 | 0xc3 if !i.osz => kind(Kind::Ret),
                0xc6 | 0xc7 if i.digit() == 0 => What {
                    access: Write,
                    rm_out: true,
                    writes: 0,
                    ..one
                },
                0xc9 if !i.osz => kind(Kind::Leave),
                0xe2 | 0xe3 if !i.asz => kind(Kind::Count),
                0xe8 => kind(Kind::Call),
                0xe9 | 0xeb => kind(Kind::Jump),
                0xf5 => What {
                    reads: CF,
                    writes: CF,
                    ..none
                },
                0xf8 | 0xf9 => What { writes: CF, ..none },
                0xfc => kind(Kind::Cld),
                0xfd => kind(Kind::Std),
                0xf6 | 0xf7 => match i.digit() {
                    0 | 1 => What {
                        access: Read,
                        ..one
                    },
                    2 | 3 => What {
                        access: Write,
                        rm_out: true,
                        writes: if i.digit() == 2 { 0 } else { ALL },
                        ..one
                    },
                    4 | 5 => What {
                        access: Read,
                        ..one
                    },
                    _ if !byte && !i.osz => What {
                        kind: Kind::Div,
                        access: Read,
                        ..one
                    },
                    _ => return Option::None,
                },
                0xfe | 0xff if i.digit() < 2 => What {
                    access: Write,
                    rm_out: true,
                    writes: ALL & !CF,
                    ..one
                },
                0xff if !i.osz => {
                    let w = What {
                        access: Read,
                        size: 8,
                        writes: 0,
                        ..one
                    };
                    match i.digit() {
                        2 => What {
                            kind: Kind::CallInd,
                            ..w
                        },
                        4 => What {
                            kind: Kind::JumpInd,
                            ..w
                        },
                        6 if mem => What {
                            kind: Kind::PushMem,
                            ..w
                        },
                        _ => return Option::None,
                    }
                }
                _ => return Option::None,
            }
        }
        1 => {
            let size = i.size();
            let two = What {
                size,
                reg: true,
                rm: true,
                writes: ALL,
                ..none
            };
            let load = What {
                access: Read,
                reg_out: true,
                ..two
            };
            let simd = What {
                access: Read,
                size: 16,
                ..none
            };
            let store = What {
                access: Write,
                ..simd
            };
            let bare = !i.osz && i.rep == 0;
            match op {
                0x05 => What {
                    reads: ALL,
                    ..kind(Kind::Syscall)
                },
                0x0d | 0x18..=0x1f => {
                    if i.rep == 0xf3 && op == 0x1e && i.is_reg() && i.modrm != 0xfa {
                        return Option::None;
                    }
                    kind(Kind::Nothing)
                }
                0x31 => kind(Kind::Rdtsc),
                0x10 | 0x12 | 0x14..=0x16 | 0x28 | 0x51..=0x5f => simd,
                0x11 | 0x13 | 0x17 | 0x29 | 0x2b => store,
                0x2a if i.rep != 0 => What {
                    size: if i.w() { 8 } else { 4 },
                    rm: true,
                    ..simd
                },
                0x2c | 0x2d if i.rep != 0 => What {
                    size: 8,
                    reg: true,
                    reg_out: true,
                    ..simd
                },
                0x2e | 0x2f => What {
                    size: 8,
                    writes: ALL,
                    ..simd
                },
                0x40..=0x4f => What {
                    reads: condition(op),
                    writes: 0,
                    ..load
                },
                0x50 if !mem => What {
                    reg: true,
                    reg_out: true,
                    ..none
                },
                0x6e if i.osz => What {
                    size: if i.w() { 8 } else { 4 },
                    rm: true,
                    ..simd
                },
                0x7e if i.osz && i.rep == 0 => What {
                    size: if i.w() { 8 } else { 4 },
                    rm: true,
                    rm_out: true,
                    ..store
                },
                0x7e if i.rep == 0xf3 => What { size: 8, ..simd },
                0x60..=0x6d | 0x6f | 0x70..=0x76 | 0x7c | 0x7d if !bare => simd,
                0x7f if !bare => store,
                0x80..=0x8f => What {
                    reads: condition(op),
                    ..kind(Kind::Cond)
                },
                0x90..=0x9f => What {
                    access: Write,
                    size: 1,
                    rm: true,
                    rm_out: true,
                    byte_rm: true,
                    reads: condition(op),
                    ..none
                },
                0xa3 | 0xab | 0xb3 | 0xbb if !mem => What {
                    rm_out: op != 0xa3,
                    writes: CF,
                    ..two
                },
                0xba if i.digit() >= 4 => What {
                    access: if i.digit() == 4 { Read } else { Write },
                    size,
                    rm: true,
                    rm_out: i.digit() != 4,
                    writes: CF,
                    ..none
                },
                0xa4 | 0xa5 | 0xac | 0xad => What {
                    access: Write,
                    rm_out: true,
                    writes: if op & 1 == 0 && i.imm & 31 != 0 {
                        ALL
                    } else {
                        0
                    },
                    ..two
                },
                0xae => match (mem, i.digit()) {
                    (true, 2 | 3) if bare => What {
                        access: if i.digit() == 2 { Read } else { Write },
                        size: 4,
                        ..none
                    },
                    (false, 5..=7) if bare => none,
                    _ => return Option::None,
                },
                0xaf => load,
                0xb0 | 0xb1 | 0xc0 | 0xc1 => What {
                    access: Write,
                    size: if op & 1 == 0 { 1 } else { size },
                    reg_out: op >= 0xc0,
                    rm_out: true,
                    byte_reg: op & 1 == 0,
                    byte_rm: op & 1 == 0,
                    ..two
                },
                0xb6 | 0xb7 | 0xbe | 0xbf => What {
                    size: 1 + (op & 1) as u32,
                    byte_rm: op & 1 == 0,
                    writes: 0,
                    ..load
                },
                0xb8 if i.rep == 0xf3 => load,
                // bsf and bsr keep the target if the source is 0
                0xbc | 0xbd => load,
                0xc3 if mem => What {
                    access: Write,
                    writes: 0,
                    ..two
                },
                0xc7 if mem && i.digit() == 1 => What {
                    access: Write,
                    size: 16,
                    writes: ZF,
                    ..none
                },
                0xc8..=0xcf => kind(Kind::Swap),
                0xc2 | 0xc6 => simd,
                0xc4 if i.osz => What {
                    size: 2,
                    rm: true,
                    ..simd
                },
                0xc5 | 0xd7 if i.osz && !mem => What {
                    reg: true,
                    reg_out: true,
                    ..none
                },
                0xd6 if i.osz => What { size: 8, ..store },
                0xe7 if i.osz => store,
                0xf7 => return Option::None,
                0xf0 if i.rep == 0xf2 => simd,
                0xd0..=0xfe if !bare && !(op == 0xd6 || op == 0xd7 || op == 0xf0) => simd,
                _ => return Option::None,
            }
        }
        2 => {
            let simd = What {
                access: Read,
                size: 16,
                ..none
            };
            match op {
                0x17 if i.osz => What {
                    writes: ALL,
                    ..simd
                },
                0x00..=0x0b | 0x10..=0x2b | 0x30..=0x41 | 0xdb..=0xdf if i.osz => simd,
                0xc8..=0xcd if sha && !i.osz && i.rep == 0 => simd,
                0xf0 | 0xf1 if i.rep == 0xf2 => What {
                    access: Read,
                    size: if op == 0xf0 { 1 } else { i.size() },
                    reg: true,
                    rm: true,
                    reg_out: true,
                    byte_rm: op == 0xf0,
                    ..none
                },
                0xf0 | 0xf1 if i.rep == 0 && mem => What {
                    access: if op == 0xf0 { Read } else { Write },
                    size: i.size(),
                    reg: true,
                    reg_out: op == 0xf0,
                    ..none
                },
                _ => return Option::None,
            }
        }
        _ => {
            let simd = What {
                access: Read,
                size: 16,
                ..none
            };
            match op {
                0x14..=0x17 if i.osz => What {
                    access: Write,
                    size: if i.w() { 8 } else { 4 },
                    rm: true,
                    rm_out: true,
                    ..simd
                },
                0x20 | 0x22 if i.osz => What {
                    size: if i.w() { 8 } else { 4 },
                    rm: true,
                    ..simd
                },
                0x60..=0x63 if i.osz => What {
                    writes: ALL,
                    ..simd
                },
                0x08..=0x0f | 0x21 | 0x40..=0x44 | 0xdf if i.osz => simd,
                0xcc if sha && !i.osz => simd,
                _ => return Option::None,
            }
        }
    })
}

fn vex(i: &Insn, none: What) -> Option<What> {
    use Access::*;
    let mem = !i.is_reg();
    let op = i.op;
    let wide = if i.l { 32 } else { 16 };
    let g = if i.w() { 8 } else { 4 };
    let simd = What {
        access: Read,
        size: wide,
        ..none
    };
    let store = What {
        access: Write,
        ..simd
    };
    let general = What {
        access: Read,
        size: g,
        reg: true,
        rm: true,
        v: true,
        reg_out: true,
        ..none
    };
    Some(match i.map {
        1 => match op {
            0x77 => none,
            0x10 | 0x12 | 0x14..=0x16 | 0x28 | 0x51..=0x6d | 0x6f..=0x76 | 0x7c | 0x7d => simd,
            0x11 | 0x13 | 0x17 | 0x29 | 0x2b | 0x7f | 0xe7 => store,
            0xd6 => What { size: 8, ..store },
            0x2a => What {
                size: g,
                rm: true,
                ..simd
            },
            0x2c | 0x2d => What {
                size: 8,
                reg: true,
                reg_out: true,
                ..simd
            },
            0x2e | 0x2f => What {
                size: 8,
                writes: ALL,
                ..simd
            },
            0x50 | 0xc5 | 0xd7 if !mem => What {
                reg: true,
                reg_out: true,
                ..none
            },
            0x6e => What {
                size: g,
                rm: true,
                ..simd
            },
            0x7e if i.osz => What {
                size: g,
                rm: true,
                rm_out: true,
                ..store
            },
            0x7e if i.rep == 0xf3 => What { size: 8, ..simd },
            0xae if mem && matches!(i.digit(), 2 | 3) => What {
                access: if i.digit() == 2 { Read } else { Write },
                size: 4,
                ..none
            },
            0xc2 | 0xc6 => simd,
            0xc4 => What {
                size: 2,
                rm: true,
                ..simd
            },
            0xf7 => return Option::None,
            0xd0..=0xfe if op != 0xd7 => simd,
            _ => return Option::None,
        },
        2 => match op {
            0x0e | 0x0f | 0x17 => What {
                writes: ALL,
                ..simd
            },
            0x00..=0x0d | 0x13 | 0x16 | 0x18..=0x2b | 0x30..=0x41 | 0x45..=0x47 => simd,
            0x58..=0x5a | 0x78 | 0x79 | 0x96..=0x9f | 0xa6..=0xaf | 0xb6..=0xbf => simd,
            0xdb..=0xdf => simd,
            0xf2 => What {
                writes: ALL,
                ..general
            },
            0xf3 => What {
                reg: false,
                writes: ALL,
                ..general
            },
            0xf5 if i.rep == 0 => What {
                writes: ALL,
                ..general
            },
            0xf5 | 0xf6 => general,
            0xf7 => What {
                writes: if i.osz || i.rep != 0 { 0 } else { ALL },
                ..general
            },
            _ => return Option::None,
        },
        _ => match op {
            0xf0 => What {
                v: false,
                ..general
            },
            0x14..=0x17 => What {
                access: Write,
                size: g,
                rm: true,
                rm_out: true,
                ..simd
            },
            0x20 | 0x22 => What {
                size: g,
                rm: true,
                ..simd
            },
            0x19 | 0x39 | 0x1d => store,
            0x60..=0x63 => What {
                writes: ALL,
                ..simd
            },
            0x00..=0x0f | 0x18 | 0x21 | 0x38 | 0x40..=0x4c | 0xdf => simd,
            _ => return Option::None,
        },
    })
}

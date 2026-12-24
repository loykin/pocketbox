//! Instructions computed in Rust because the host has no counterpart that is worth emitting.

use super::State;

/// Whether `run` knows instruction w.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub fn knows(w: u32) -> bool {
    // SHA1C/P/M, SHA1SU0, SHA256H, SHA256H2, SHA256SU1
    (w & 0xffe0_8c00 == 0x5e00_0000 && w >> 12 & 7 < 7)
        // SHA1H, SHA1SU1, SHA256SU0
        || matches!(w & 0xffff_fc00, 0x5e28_0800 | 0x5e28_1800 | 0x5e28_2800)
        // SHA512H, SHA512H2, SHA512SU1, SHA512SU0
        || matches!(w & 0xffe0_fc00, 0xce60_8000 | 0xce60_8400 | 0xce60_8800)
        || w & 0xffff_fc00 == 0xcec0_8000
        // CRC32B, H, W, X
        || matches!(w & 0xffe0_fc00, 0x1ac0_4000 | 0x1ac0_4400 | 0x1ac0_4800 | 0x9ac0_4c00)
}

fn words(v: [u64; 2]) -> [u32; 4] {
    [
        v[0] as u32,
        (v[0] >> 32) as u32,
        v[1] as u32,
        (v[1] >> 32) as u32,
    ]
}

fn quad(w: [u32; 4]) -> [u64; 2] {
    [
        w[0] as u64 | (w[1] as u64) << 32,
        w[2] as u64 | (w[3] as u64) << 32,
    ]
}

pub fn run(st: &mut State, w: u32) {
    let (d, n, m) = (
        w as usize & 31,
        (w >> 5) as usize & 31,
        (w >> 16) as usize & 31,
    );
    let (vd, vn, vm) = (st.v[d], st.v[n], st.v[m]);
    if w >> 24 == 0x5e {
        let (a, b, c) = (words(vd), words(vn), words(vm));
        st.v[d] = quad(if w >> 21 & 1 == 1 {
            match w >> 12 & 3 {
                0 => [b[0].rotate_left(30), 0, 0, 0],
                1 => sha1su1(a, b),
                _ => sha256su0(a, b),
            }
        } else {
            match w >> 12 & 7 {
                op @ 0..=2 => sha1(op, a, b[0], c),
                3 => sha1su0(a, b, c),
                4 => sha256h(a, b, c).0,
                5 => sha256h(b, a, c).1,
                _ => sha256su1(a, b, c),
            }
        });
    } else if w >> 24 == 0xce {
        st.v[d] = match (w >> 21, w >> 10 & 3) {
            (0x676, _) => sha512su0(vd, vn),
            (_, 0) => sha512h(vd, vn, vm),
            (_, 1) => sha512h2(vd, vn, vm),
            _ => sha512su1(vd, vn, vm),
        };
    } else {
        let value = if m == 31 { 0 } else { st.x[m] };
        let mut crc = if n == 31 { 0 } else { st.x[n] as u32 };
        for byte in value.to_le_bytes().iter().take(1 << (w >> 10 & 3)) {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = crc >> 1 ^ (crc & 1).wrapping_neg() & 0xedb8_8320;
            }
        }
        if d != 31 {
            st.x[d] = crc as u64;
        }
    }
}

fn sha1(op: u32, mut a: [u32; 4], mut e: u32, w: [u32; 4]) -> [u32; 4] {
    for k in w {
        let [x, y, z] = [a[1], a[2], a[3]];
        let f = match op {
            0 => x & y | !x & z,
            1 => x ^ y ^ z,
            _ => x & y | x & z | y & z,
        };
        let t = a[0]
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k);
        e = a[3];
        a = [t, a[0], a[1].rotate_left(30), a[2]];
    }
    a
}

fn sha1su0(d: [u32; 4], n: [u32; 4], m: [u32; 4]) -> [u32; 4] {
    let t = [d[2], d[3], n[0], n[1]];
    std::array::from_fn(|i| t[i] ^ d[i] ^ m[i])
}

fn sha1su1(d: [u32; 4], n: [u32; 4]) -> [u32; 4] {
    let t = [d[0] ^ n[1], d[1] ^ n[2], d[2] ^ n[3], d[3]];
    let r = t.map(|x| x.rotate_left(1));
    [r[0], r[1], r[2], r[3] ^ t[0].rotate_left(2)]
}

/// Four rounds from (abcd, efgh): the new pair.
fn sha256h(mut x: [u32; 4], mut y: [u32; 4], w: [u32; 4]) -> ([u32; 4], [u32; 4]) {
    for k in w {
        let ch = y[0] & y[1] | !y[0] & y[2];
        let maj = x[0] & x[1] | x[0] & x[2] | x[1] & x[2];
        let s1 = y[0].rotate_right(6) ^ y[0].rotate_right(11) ^ y[0].rotate_right(25);
        let s0 = x[0].rotate_right(2) ^ x[0].rotate_right(13) ^ x[0].rotate_right(22);
        let t = y[3].wrapping_add(s1).wrapping_add(ch).wrapping_add(k);
        let e = x[3].wrapping_add(t);
        x = [t.wrapping_add(s0).wrapping_add(maj), x[0], x[1], x[2]];
        y = [e, y[0], y[1], y[2]];
    }
    (x, y)
}

fn sha256su0(d: [u32; 4], n: [u32; 4]) -> [u32; 4] {
    let t = [d[1], d[2], d[3], n[0]];
    std::array::from_fn(|i| {
        let x = t[i];
        d[i].wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ x >> 3)
    })
}

fn sha256su1(d: [u32; 4], n: [u32; 4], m: [u32; 4]) -> [u32; 4] {
    let s = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ x >> 10;
    let t = [n[1], n[2], n[3], m[0]];
    let a = s(m[2]).wrapping_add(d[0]).wrapping_add(t[0]);
    let b = s(m[3]).wrapping_add(d[1]).wrapping_add(t[1]);
    let c = s(a).wrapping_add(d[2]).wrapping_add(t[2]);
    let e = s(b).wrapping_add(d[3]).wrapping_add(t[3]);
    [a, b, c, e]
}

fn sha512h(d: [u64; 2], n: [u64; 2], m: [u64; 2]) -> [u64; 2] {
    let s = |x: u64| x.rotate_right(14) ^ x.rotate_right(18) ^ x.rotate_right(41);
    let ch = |x: u64, y: u64, z: u64| x & y ^ !x & z;
    let hi = ch(m[1], n[0], n[1])
        .wrapping_add(s(m[1]))
        .wrapping_add(d[1]);
    let t = hi.wrapping_add(m[0]);
    let lo = ch(t, m[1], n[0]).wrapping_add(s(t)).wrapping_add(d[0]);
    [lo, hi]
}

fn sha512h2(d: [u64; 2], n: [u64; 2], m: [u64; 2]) -> [u64; 2] {
    let s = |x: u64| x.rotate_right(28) ^ x.rotate_right(34) ^ x.rotate_right(39);
    let maj = |x: u64, y: u64, z: u64| x & y ^ x & z ^ y & z;
    let hi = maj(m[0], n[0], m[1])
        .wrapping_add(s(m[0]))
        .wrapping_add(d[1]);
    let lo = maj(hi, m[0], m[1]).wrapping_add(s(hi)).wrapping_add(d[0]);
    [lo, hi]
}

fn sha512su0(d: [u64; 2], n: [u64; 2]) -> [u64; 2] {
    let s = |x: u64| x.rotate_right(1) ^ x.rotate_right(8) ^ x >> 7;
    [d[0].wrapping_add(s(d[1])), d[1].wrapping_add(s(n[0]))]
}

fn sha512su1(d: [u64; 2], n: [u64; 2], m: [u64; 2]) -> [u64; 2] {
    let s = |x: u64| x.rotate_right(19) ^ x.rotate_right(61) ^ x >> 6;
    std::array::from_fn(|i| d[i].wrapping_add(s(n[i])).wrapping_add(m[i]))
}

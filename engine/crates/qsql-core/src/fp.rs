//! A float as decimal digits and decimal digits as a float, the way SQLite converts them
//! since 3.53 (`sqlite3Fp2Convert10` and `sqlite3Fp10Convert2` of its util.c, the latter
//! after Russ Cox's fpfmt): one multiplication of 64 by 64 bits with a power of ten taken
//! from a table. What a query writes of a REAL and reads of a text has to be the same digit
//! for digit, so the arithmetic is SQLite's and not the standard library's.

/// 10^p for p from 0 to 26: its highest 64 bits (SQLite's `aBase`).
const TEN_TO: [u64; 27] = [
    0x8000000000000000, 0xa000000000000000, 0xc800000000000000, 0xfa00000000000000, 0x9c40000000000000, 0xc350000000000000, 0xf424000000000000, 0x9896800000000000, 0xbebc200000000000,
    0xee6b280000000000, 0x9502f90000000000, 0xba43b74000000000, 0xe8d4a51000000000, 0x9184e72a00000000, 0xb5e620f480000000, 0xe35fa931a0000000, 0x8e1bc9bf04000000, 0xb1a2bc2ec5000000,
    0xde0b6b3a76400000, 0x8ac7230489e80000, 0xad78ebc5ac620000, 0xd8d726b7177a8000, 0x878678326eac9000, 0xa968163f0a57b400, 0xd3c21bcecceda100, 0x84595161401484a0, 0xa56fa5b99019a5c8,
];
/// 10^(27 g) for g from -13 to 12: its highest 64 bits and the 32 after them, rounded
/// (SQLite's `aScale` and `aScaleLo`; the one for g = 0 is 10^-1, which is asked for by itself).
const TEN_TO_27: [(u64, u32); 26] = [
    (0x8049a4ac0c5811ae, 0x205b896d),
    (0xcf42894a5dce35ea, 0x52064cad),
    (0xa76c582338ed2621, 0xaf2af2b8),
    (0x873e4f75e2224e68, 0x5a7744a7),
    (0xda7f5bf590966848, 0xaf39a475),
    (0xb080392cc4349dec, 0xbd8d794e),
    (0x8e938662882af53e, 0x547eb47b),
    (0xe65829b3046b0afa, 0x0cb4a5a3),
    (0xba121a4650e4ddeb, 0x92f34d62),
    (0x964e858c91ba2655, 0x3a6a07f9),
    (0xf2d56790ab41c2a2, 0xfae27299),
    (0xc428d05aa4751e4c, 0xaa97e14c),
    (0x9e74d1b791e07e48, 0x775ea265),
    (0xcccccccccccccccc, 0xcccccccc),
    (0xcecb8f27f4200f3a, 0x00000000),
    (0xa70c3c40a64e6c51, 0x999090b6),
    (0x86f0ac99b4e8dafd, 0x69a028bb),
    (0xda01ee641a708de9, 0xe80e6f48),
    (0xb01ae745b101e9e4, 0x5ec05dd0),
    (0x8e41ade9fbebc27d, 0x14588f14),
    (0xe5d3ef282a242e81, 0x8f1668c9),
    (0xb9a74a0637ce2ee1, 0x6d953e2c),
    (0x95f83d0a1fb69cd9, 0x4abdaf10),
    (0xf24a01a73cf2dccf, 0xbc633b39),
    (0xc3b8358109e84f07, 0x0a862f81),
    (0x9e19db92b4e31ba9, 0x6c07a2c2),
];

/// The highest 64 bits of `a` times `b`, and the lowest.
fn times(a: u64, b: u64) -> (u64, u64) {
    let r = a as u128 * b as u128;
    ((r >> 64) as u64, r as u64)
}

/// The highest 64 bits of 10^p, for p from -348 to 347, and the 32 bits after them (SQLite's
/// `powerOfTen`: a power outside 0 to 26 is one of the table's, times one of 0 to 26).
fn power_of_ten(p: i32) -> (u64, u32) {
    let (g, n) = match p {
        -1 => return TEN_TO_27[13],
        0..27 => return (TEN_TO[p as usize], 0),
        _ => (p.div_euclid(27), p.rem_euclid(27)),
    };
    let (s, s_lo) = TEN_TO_27[(g + 13) as usize];
    if n == 0 {
        return (s, s_lo);
    }
    // (the upper 96 of the 160 bits of the product)
    let r = s as u128 * TEN_TO[n as usize] as u128 + ((s_lo as u128 * TEN_TO[n as usize] as u128) >> 32);
    let (mut x, mut lo) = ((r >> 64) as u64, (r >> 32) as u32);
    if x >> 63 == 0 {
        x = x << 1 | (lo >> 31) as u64;
        lo = lo << 1 | 1;
    }
    (x, lo)
}

/// floor(log2(10^p)) and floor(log10(2^p)), near enough for the exponents of a float.
fn pwr10to2(p: i32) -> i32 {
    (p * 108_853) >> 15
}
fn pwr2to10(p: i32) -> i32 {
    (p * 78_913) >> 18
}

/// `m` times 2^e as a whole number of at least `n` digits and a power of ten (SQLite's
/// `sqlite3Fp2Convert10`); the highest bit of `m` is set. 18 digits are rounded, fewer are cut.
pub(crate) fn to_decimal(m: u64, e: i32, n: i32) -> (u64, i32) {
    let p = n - 1 - pwr2to10(e + 63);
    let h = times(m, power_of_ten(p).0).0;
    let shift = -(e + pwr10to2(p) + 1);
    if n == 18 {
        let h = h >> (shift - 1);
        ((h + ((h << 1) & 2)) >> 1, -p)
    } else {
        (h >> shift, -p)
    }
}

/// The float nearest to `d` times 10^p (SQLite's `sqlite3Fp10Convert2`, after Russ Cox's
/// fpfmt); `d` is not 0.
pub(crate) fn from_decimal(d: u64, p: i32) -> f64 {
    if p < -348 {
        return 0.0;
    }
    if p > 347 {
        return f64::INFINITY;
    }
    let b = 64 - d.leading_zeros() as i32;
    let lp = pwr10to2(p);
    let mut e = 53 - b - lp;
    if e > 1074 {
        if e >= 1130 {
            return 0.0;
        }
        e = 1074;
    }
    let s = -(e - (64 - b) + lp + 3);
    let (mut high, mut low) = power_of_ten(p);
    if low != 0 {
        high = high.wrapping_add(1);
        low = !low;
    }
    let x = d << (64 - b);
    let (mut hi, lo) = times(x, high);
    let mid1 = (lo >> 32) as u32;
    let mut sticky = 1;
    if hi & ((1u64 << s) - 1) == 0 {
        let mid2 = (times(x, (low as u64) << 32).0 >> 32) as u32;
        sticky = (mid1.wrapping_sub(mid2) > 1) as u64;
        hi -= (mid1 < mid2) as u64;
    }
    let mut u = (hi >> s) | sticky;
    if u >= (1u64 << 55) - 2 {
        u = (u >> 1) | (u & 1);
        e -= 1;
    }
    let mut m = (u + 1 + ((u >> 2) & 1)) >> 2;
    if e <= -972 {
        return f64::INFINITY;
    }
    if m & (1 << 52) != 0 {
        m = (m & !(1u64 << 52)) | (((1075 - e) as u64) << 52);
    }
    f64::from_bits(m)
}

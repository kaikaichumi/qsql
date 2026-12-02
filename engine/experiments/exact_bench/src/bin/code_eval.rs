//! Cost of evaluating one 1-bit RaBitQ code against a query: the engine's byte LUT (one f32 table
//! entry per code byte, unquantized query) versus the paper's 4-bit query with popcounts.
//!
//! usage: code_eval [n]

use std::hint::black_box;
use std::time::Instant;

const WORDS: usize = 16; // 1024 bits

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let mut s = 0x1234_5678u64;
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    let codes: Vec<u64> = (0..n * WORDS).map(|_| next()).collect();
    let lut: Vec<f32> = (0..WORDS * 8 * 256).map(|_| (next() % 1000) as f32 / 1000.0).collect();
    let planes: [Vec<u64>; 4] = std::array::from_fn(|_| (0..WORDS).map(|_| next()).collect());

    // byte LUT, as in the engine's code_sum (4 accumulators)
    let lut_sum = |code: &[u64]| -> f32 {
        let mut acc = [0f32; 4];
        for (j, &x) in code.iter().enumerate() {
            let base = j * 8 * 256;
            for byte in 0..8 {
                acc[byte & 3] += lut[base + byte * 256 + ((x >> (8 * byte)) & 0xff) as usize];
            }
        }
        acc.iter().sum()
    };
    // 4-bit query: Σ_b 2^b · popcount(code & plane_b)
    let pop_sum = |code: &[u64]| -> u32 {
        let mut acc = [0u32; 4];
        for (j, &x) in code.iter().enumerate() {
            for b in 0..4 {
                acc[b] += (x & planes[b][j]).count_ones();
            }
        }
        acc[0] + 2 * acc[1] + 4 * acc[2] + 8 * acc[3]
    };

    for round in 0..3 {
        let t = Instant::now();
        let mut total = 0f32;
        for c in codes.chunks_exact(WORDS) { total += lut_sum(black_box(c)); }
        let lut_ns = t.elapsed().as_nanos() as f64 / n as f64;
        let t = Instant::now();
        let mut total2 = 0u64;
        for c in codes.chunks_exact(WORDS) { total2 += pop_sum(black_box(c)) as u64; }
        let pop_ns = t.elapsed().as_nanos() as f64 / n as f64;
        if round == 2 {
            println!("{n} codes of {} bits: byte LUT {lut_ns:.1} ns/code, 4-bit popcount {pop_ns:.1} ns/code ({:.1}x)  [{total:.0} {total2}]", WORDS * 64, lut_ns / pop_ns);
        }
    }
}

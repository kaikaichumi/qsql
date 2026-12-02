//! How fast can an *exact* top-k scan be made without giving up exactness?
//!
//! Variants, all verified against a plain f32 scan:
//!   f32 full      – the current Qsql exact path (row-major f32, threads)
//!   f32 pruned    – same data, candidates visited cluster-by-cluster nearest first, each vector
//!                   abandoned as soon as its partial squared distance exceeds the k-th best
//!   int8 full     – scan a per-vector-scaled int8 copy; |‖q−x̂‖ − ‖q−x‖| ≤ ‖x̂−x‖ is a deterministic
//!                   bound, so everything within the bound of the k-th upper bound is reranked in f32
//!   int8 pruned   – int8 copy, nearest-first order and partial-distance abandonment
//!
//! usage: exact_bench [n] [clustered|random] [threads]

use std::collections::BinaryHeap;
use std::time::Instant;

const D: usize = 1024;
const BLOCK: usize = 128;
const NB: usize = D / BLOCK;
const K: [usize; 2] = [10, 100];
const QUERIES: usize = 20;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unif(&mut self) -> f64 {
        ((self.next() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        (-2.0 * self.unif().ln()).sqrt() * (std::f64::consts::TAU * self.unif()).cos()
    }
}

fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>().sqrt() as f32;
    v.iter_mut().for_each(|x| *x /= n);
}

fn l2sq(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for l in 0..8 {
            let d = x[l] - y[l];
            acc[l] += d * d;
        }
    }
    acc.iter().sum()
}

fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    let mut acc = [0i32; 16];
    for (x, y) in a.chunks_exact(16).zip(b.chunks_exact(16)) {
        for l in 0..16 {
            acc[l] += (x[l] as i16 * y[l] as i16) as i32;
        }
    }
    acc.iter().sum()
}

/// Per-vector int8 code: symmetric scale, block norms and the exact quantization error norm.
struct Q8 {
    codes: Vec<i8>,        // n × D
    scale: Vec<f32>,       // n
    bnorm: Vec<i32>,       // n × NB: Σ c² per block
    err: Vec<f32>,         // n: ‖x̂ − x‖ rounded up
}

fn quantize(v: &[f32]) -> (Vec<i8>, f32, [i32; NB], f32) {
    let maxabs = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    let s = if maxabs > 0.0 { maxabs / 127.0 } else { 1.0 };
    let codes: Vec<i8> = v.iter().map(|x| (x / s).round().clamp(-127.0, 127.0) as i8).collect();
    let mut bnorm = [0i32; NB];
    for (b, blk) in codes.chunks_exact(BLOCK).enumerate() {
        bnorm[b] = blk.iter().map(|c| (*c as i32) * (*c as i32)).sum();
    }
    let err = v.iter().zip(&codes).map(|(x, c)| { let d = *x as f64 - (*c as f64) * (s as f64); d * d }).sum::<f64>().sqrt();
    (codes, s, bnorm, (err * (1.0 + 1e-6) + 1e-9) as f32)
}

fn build_q8(data: &[f32], n: usize) -> Q8 {
    let mut q = Q8 { codes: Vec::with_capacity(n * D), scale: Vec::with_capacity(n), bnorm: Vec::with_capacity(n * NB), err: Vec::with_capacity(n) };
    for i in 0..n {
        let (c, s, b, e) = quantize(&data[i * D..(i + 1) * D]);
        q.codes.extend_from_slice(&c);
        q.scale.push(s);
        q.bnorm.extend_from_slice(&b);
        q.err.push(e);
    }
    q
}

#[derive(Clone, Copy, PartialEq)]
struct Ent(f64, u32);
impl Eq for Ent {}
impl PartialOrd for Ent { fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) } }
impl Ord for Ent { fn cmp(&self, o: &Self) -> std::cmp::Ordering { self.0.total_cmp(&o.0).then(self.1.cmp(&o.1)) } }

struct TopK { k: usize, heap: BinaryHeap<Ent> }
impl TopK {
    fn new(k: usize) -> Self { TopK { k, heap: BinaryHeap::new() } }
    fn bound(&self) -> f64 { if self.heap.len() < self.k { f64::INFINITY } else { self.heap.peek().unwrap().0 } }
    fn push(&mut self, d: f64, id: u32) {
        if self.heap.len() < self.k { self.heap.push(Ent(d, id)); }
        else if d < self.heap.peek().unwrap().0 { self.heap.pop(); self.heap.push(Ent(d, id)); }
    }
    fn sorted(self) -> Vec<Ent> { let mut v = self.heap.into_vec(); v.sort(); v }
}

fn merge(parts: Vec<TopK>, k: usize) -> Vec<Ent> {
    let mut all: Vec<Ent> = parts.into_iter().flat_map(|t| t.heap.into_vec()).collect();
    all.sort();
    all.truncate(k);
    all
}

fn exact_dist(data: &[f32], q: &[f32], id: u32) -> f64 { (l2sq(q, &data[id as usize * D..(id as usize + 1) * D]) as f64).sqrt() }

// ---- f32 full ----
fn f32_full(data: &[f32], q: &[f32], order: &[u32], k: usize, threads: usize) -> (Vec<Ent>, f64) {
    let per = order.len().div_ceil(threads);
    let parts = std::thread::scope(|sc| {
        let hs: Vec<_> = order.chunks(per).map(|part| sc.spawn(move || {
            let mut top = TopK::new(k);
            for &id in part { top.push(exact_dist(data, q, id), id); }
            top
        })).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    (merge(parts, k), 1.0)
}

// ---- f32 pruned: abandon after each block once partial distance exceeds the k-th ----
fn f32_pruned(data: &[f32], q: &[f32], order: &[u32], k: usize, threads: usize) -> (Vec<Ent>, f64) {
    // interleave so every thread sees near clusters early
    let parts = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads).map(|t| sc.spawn(move || {
            let mut top = TopK::new(k);
            let mut blocks = 0usize;
            for &id in order.iter().skip(t).step_by(threads) {
                let v = &data[id as usize * D..(id as usize + 1) * D];
                let tau2 = { let b = top.bound(); b * b };
                let mut partial = 0f32;
                let mut alive = true;
                for b in 0..NB {
                    partial += l2sq(&q[b * BLOCK..(b + 1) * BLOCK], &v[b * BLOCK..(b + 1) * BLOCK]);
                    blocks += 1;
                    if (partial as f64) > tau2 { alive = false; break; }
                }
                if alive { top.push((partial as f64).sqrt(), id); }
            }
            (top, blocks)
        })).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    let blocks: usize = parts.iter().map(|p| p.1).sum();
    (merge(parts.into_iter().map(|p| p.0).collect(), k), blocks as f64 / (order.len() * NB) as f64)
}

struct Q8Query { codes: Vec<i8>, scale: f32, bnorm: [i32; NB], err: f32 }

fn q8_query(q: &[f32]) -> Q8Query {
    let (codes, scale, bnorm, err) = quantize(q);
    Q8Query { codes, scale, bnorm, err }
}

/// int8 scan; `prune` enables block-wise abandonment. Returns exact top-k, rerank count, fraction of blocks read.
fn int8_scan(data: &[f32], q8: &Q8, q: &[f32], qq: &Q8Query, order: &[u32], k: usize, threads: usize, prune: bool) -> (Vec<Ent>, usize, f64) {
    let parts = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads).map(|t| sc.spawn(move || {
            let mut top = TopK::new(k);          // by upper bound
            let mut cands: Vec<(f64, u32)> = Vec::new();   // (lower bound, id)
            let mut blocks = 0usize;
            let sq = qq.scale as f64;
            for &id in order.iter().skip(t).step_by(threads) {
                let i = id as usize;
                let c = &q8.codes[i * D..(i + 1) * D];
                let s = q8.scale[i] as f64;
                let e = (q8.err[i] + qq.err) as f64;
                let tau = top.bound();
                let mut d2 = 0f64;
                let mut alive = true;
                for b in 0..NB {
                    let dot = dot_i8(&qq.codes[b * BLOCK..(b + 1) * BLOCK], &c[b * BLOCK..(b + 1) * BLOCK]) as f64;
                    d2 += sq * sq * qq.bnorm[b] as f64 + s * s * q8.bnorm[i * NB + b] as f64 - 2.0 * sq * s * dot;
                    blocks += 1;
                    if prune && d2.max(0.0).sqrt() - e > tau { alive = false; break; }
                }
                if !alive { continue; }
                let d = d2.max(0.0).sqrt();
                if d - e <= tau { cands.push((d - e, id)); top.push(d + e, id); }
            }
            (top, cands, blocks)
        })).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    let blocks: usize = parts.iter().map(|p| p.2).sum();
    let tau = merge(parts.iter().map(|p| TopK { k, heap: p.0.heap.clone() }).collect(), k).last().unwrap().0;
    let mut out = TopK::new(k);
    let mut reranked = 0;
    for p in &parts {
        for &(lb, id) in &p.1 {
            if lb <= tau { reranked += 1; out.push(exact_dist(data, q, id), id); }
        }
    }
    (out.sorted(), reranked, blocks as f64 / (order.len() * NB) as f64)
}

fn median(xs: &mut [f64]) -> f64 { xs.sort_by(f64::total_cmp); xs[xs.len() / 2] }

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let clustered = args.get(2).map(|s| s != "random").unwrap_or(true);
    let threads: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(std::thread::available_parallelism().map(|x| x.get()).unwrap_or(1));
    let mut r = Rng(7);
    let nc = (n / 200).max(16);
    let mut centres = vec![0f32; nc * D];
    for c in centres.chunks_exact_mut(D) { for x in c.iter_mut() { *x = r.normal() as f32; } normalize(c); }
    let mut data = vec![0f32; n * D];
    let mut cluster = vec![0u32; n];
    let spread = 0.8 / (D as f64).sqrt();
    for i in 0..n {
        let v = &mut data[i * D..(i + 1) * D];
        if clustered {
            let c = (r.next() % nc as u64) as usize;
            cluster[i] = c as u32;
            for (j, x) in v.iter_mut().enumerate() { *x = centres[c * D + j] + (spread * r.normal()) as f32; }
        } else {
            for x in v.iter_mut() { *x = r.normal() as f32; }
        }
        normalize(v);
    }
    let t = Instant::now();
    let q8 = build_q8(&data, n);
    println!("n={n} D={D} {} threads={threads}; int8 copy built in {:.1}s, mean err {:.4}", if clustered { "clustered" } else { "random" }, t.elapsed().as_secs_f64(),
             q8.err.iter().map(|e| *e as f64).sum::<f64>() / n as f64);

    // queries: near a cluster centre (clustered) or near a data point (random)
    let mut queries = Vec::new();
    for _ in 0..QUERIES {
        let mut q = vec![0f32; D];
        if clustered {
            let c = (r.next() % nc as u64) as usize;
            let s = 0.6 / (D as f64).sqrt();
            for (j, x) in q.iter_mut().enumerate() { *x = centres[c * D + j] + (s * r.normal()) as f32; }
        } else {
            let i = (r.next() % n as u64) as usize;
            for (j, x) in q.iter_mut().enumerate() { *x = data[i * D + j] + (0.5 / (D as f64).sqrt() * r.normal()) as f32; }
        }
        normalize(&mut q);
        queries.push(q);
    }

    // visiting order: clusters nearest the query first (what IVF gives), else natural order
    let order_for = |q: &[f32]| -> Vec<u32> {
        if !clustered { return (0..n as u32).collect(); }
        let mut cd: Vec<(f32, usize)> = (0..nc).map(|c| (l2sq(q, &centres[c * D..(c + 1) * D]), c)).collect();
        cd.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut rank = vec![0usize; nc];
        for (rk, (_, c)) in cd.iter().enumerate() { rank[*c] = rk; }
        let mut ids: Vec<u32> = (0..n as u32).collect();
        ids.sort_by_key(|&i| rank[cluster[i as usize] as usize]);
        ids
    };
    let natural: Vec<u32> = (0..n as u32).collect();

    println!("{:<14} {:>4} {:>9} {:>9} {:>9} {:>10} {:>8}", "variant", "k", "p50 ms", "min ms", "reranked", "blocks read", "exact");
    for &k in &K {
        let mut rows: Vec<(&str, Vec<f64>, Vec<usize>, Vec<f64>, bool)> = vec![
            ("f32 full", vec![], vec![], vec![], true), ("f32 pruned", vec![], vec![], vec![], true),
            ("int8 full", vec![], vec![], vec![], true), ("int8 pruned", vec![], vec![], vec![], true)];
        for q in &queries {
            let order = order_for(q);
            let qq = q8_query(q);
            let t = Instant::now(); let (truth, _) = f32_full(&data, q, &natural, k, threads); rows[0].1.push(t.elapsed().as_secs_f64() * 1e3);
            let t = Instant::now(); let (a, fr) = f32_pruned(&data, q, &order, k, threads); rows[1].1.push(t.elapsed().as_secs_f64() * 1e3); rows[1].3.push(fr);
            let t = Instant::now(); let (b, rb, fb) = int8_scan(&data, &q8, q, &qq, &natural, k, threads, false); rows[2].1.push(t.elapsed().as_secs_f64() * 1e3); rows[2].2.push(rb); rows[2].3.push(fb);
            let t = Instant::now(); let (c, rc, fc) = int8_scan(&data, &q8, q, &qq, &order, k, threads, true); rows[3].1.push(t.elapsed().as_secs_f64() * 1e3); rows[3].2.push(rc); rows[3].3.push(fc);
            let ids = |v: &Vec<Ent>| v.iter().map(|e| e.1).collect::<Vec<_>>();
            if ids(&a) != ids(&truth) { rows[1].4 = false; }
            if ids(&b) != ids(&truth) { rows[2].4 = false; }
            if ids(&c) != ids(&truth) { rows[3].4 = false; }
        }
        for (name, mut ms, rr, fr, ok) in rows {
            let min = ms.iter().cloned().fold(f64::INFINITY, f64::min);
            let rer = if rr.is_empty() { "-".to_string() } else { format!("{:.0}", rr.iter().sum::<usize>() as f64 / rr.len() as f64) };
            let frac = if fr.is_empty() { "100%".to_string() } else { format!("{:.1}%", 100.0 * fr.iter().sum::<f64>() / fr.len() as f64) };
            println!("{:<14} {:>4} {:>9.2} {:>9.2} {:>9} {:>10} {:>8}", name, k, median(&mut ms), min, rer, frac, if ok { "yes" } else { "NO" });
        }
    }
}

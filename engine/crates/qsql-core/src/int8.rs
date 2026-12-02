//! An int8 copy of every vector with a deterministic distance bound (milestone E3).
//!
//! Each vector x is kept as x̂ = s·c with c ∈ [−127, 127]^dim, together with ‖c‖² and the
//! quantization error e_x = ‖x̂ − x‖ rounded up. A query is quantized the same way. Dot products
//! of codes are exact integers, so with d̂ = ‖q̂ − x̂‖ the triangle inequality gives
//!
//! ```text
//! d̂ − e_q − e_x ≤ ‖q − x‖ ≤ d̂ + e_q + e_x
//! ```
//!
//! deterministically; RaBitQ's bound is probabilistic and cannot promise an exact answer. An
//! exact scan keeps the k smallest upper bounds and computes the f32 distance only for vectors
//! whose lower bound does not exceed the k-th upper bound. Every vector that could be in the
//! top k is among those, so the answer is identical to the f32 scan while reading a quarter of
//! the bytes. The approximate search applies the same bound to the survivors of its 1-bit codes
//! before reading any f32 vector.
//!
//! Since E5 the codes live in a paged array (on disk under a memory budget); the per-slot
//! scale, norm and error stay in memory.

use std::sync::Arc;

use crate::error::Result;
use crate::paged::{PagedArray, PagedMeta};
use crate::store::{Checkpoint, Store};

/// Slack for the f64 arithmetic that combines the exact integer products, relative to the
/// vectors' norms; the rounding error is about 1e-16, so this is a wide margin.
const ROUNDING: f64 = 1e-6;
/// The quantization error is computed in f64 and rounded up by this factor before it is stored
/// as f32, so the stored value is never below the true error.
const ERR_UP: f64 = 1.0 + 1e-6;

pub struct Quantized {
    dim: usize,
    /// `dim` codes per slot.
    codes: PagedArray<i8>,
    scale: Vec<f32>,
    /// Σ c², exact.
    norm2: Vec<i32>,
    /// ‖x̂ − x‖, rounded up.
    err: Vec<f32>,
}

/// A quantized query.
pub struct Code {
    codes: Vec<i8>,
    scale: f64,
    norm2: f64,
    err: f64,
    /// s·‖c‖: the query's quantized norm, for the rounding slack.
    norm: f64,
}

/// Quantize `v` into `out`; returns (scale, Σ c², rounded-up error).
fn quantize(v: &[f32], out: &mut [i8]) -> (f32, i32, f32) {
    let maxabs = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    let s = if maxabs > 0.0 && maxabs.is_finite() { maxabs / 127.0 } else { 1.0 };
    let mut norm2 = 0i32;
    let mut err = 0f64;
    for (x, c) in v.iter().zip(out.iter_mut()) {
        let code = (x / s).round().clamp(-127.0, 127.0) as i8;
        *c = code;
        norm2 += code as i32 * code as i32;
        // s·code is exact in f64 (24-bit mantissa times a 7-bit integer)
        let d = *x as f64 - s as f64 * code as f64;
        err += d * d;
    }
    (s, norm2, (err.sqrt() * ERR_UP) as f32)
}

/// Exact dot product of two codes, accumulated in sixteen lanes so the compiler vectorizes it.
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    let mut acc = [0i32; 16];
    let (ac, bc) = (a.chunks_exact(16), b.chunks_exact(16));
    let (ar, br) = (ac.remainder(), bc.remainder());
    for (x, y) in ac.zip(bc) {
        for l in 0..16 {
            acc[l] += x[l] as i16 as i32 * y[l] as i16 as i32;
        }
    }
    let mut s: i32 = acc.iter().sum();
    for (x, y) in ar.iter().zip(br) {
        s += *x as i32 * *y as i32;
    }
    s
}

/// The in-memory part of the copy, as a checkpoint records it.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct Sidecar {
    pub codes: PagedMeta,
    pub scale: Vec<f32>,
    pub norm2: Vec<i32>,
    pub err: Vec<f32>,
}

impl Quantized {
    pub fn new(dim: usize, store: Arc<Store>, keep: bool) -> Self {
        Quantized { dim, codes: PagedArray::new(store, dim, keep), scale: Vec::new(), norm2: Vec::new(), err: Vec::new() }
    }

    pub fn restore(dim: usize, store: Arc<Store>, keep: bool, side: Sidecar) -> Self {
        Quantized { dim, codes: PagedArray::restore(store, &side.codes, keep), scale: side.scale, norm2: side.norm2, err: side.err }
    }

    pub fn sidecar(&self) -> Sidecar {
        Sidecar { codes: self.codes.meta(), scale: self.scale.clone(), norm2: self.norm2.clone(), err: self.err.clone() }
    }

    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        self.codes.flush(cp)
    }

    /// Give every page back to the store (the copy is being dropped).
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        self.codes.release(cp);
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.codes.set_keep(keep);
    }

    pub fn resident_bytes(&self) -> usize {
        self.codes.resident_bytes() + self.scale.len() * 12
    }

    /// Bytes of code pages held in memory.
    pub fn page_bytes(&self) -> usize {
        self.codes.resident_bytes()
    }

    pub fn slots(&self) -> usize {
        self.scale.len()
    }

    /// Add one (zero) slot at the end.
    pub fn push_slot(&mut self) -> Result<()> {
        self.codes.push(&vec![0i8; self.dim])?;
        self.scale.push(1.0);
        self.norm2.push(0);
        self.err.push(0.0);
        Ok(())
    }

    pub fn set(&mut self, slot: usize, v: &[f32]) -> Result<()> {
        let mut c = vec![0i8; self.dim];
        let (s, n2, e) = quantize(v, &mut c);
        self.codes.set(slot, &c)?;
        self.scale[slot] = s;
        self.norm2[slot] = n2;
        self.err[slot] = e;
        Ok(())
    }

    /// Mean stored quantization error over the given slots, for status and tests.
    pub fn mean_err(&self, slots: impl Iterator<Item = u32>) -> f64 {
        let (mut sum, mut n) = (0f64, 0usize);
        for s in slots {
            sum += self.err[s as usize] as f64;
            n += 1;
        }
        if n == 0 {
            0.0
        } else {
            sum / n as f64
        }
    }

    pub fn query(&self, q: &[f32]) -> Code {
        let mut codes = vec![0i8; self.dim];
        let (s, n2, e) = quantize(q, &mut codes);
        Code { codes, scale: s as f64, norm2: n2 as f64, err: e as f64, norm: s as f64 * (n2 as f64).sqrt() }
    }

    /// A deterministic interval for ‖q − x_slot‖ given the slot's codes.
    #[inline]
    fn bounds_in(&self, qc: &Code, slot: usize, c: &[i8]) -> (f64, f64) {
        let s = self.scale[slot] as f64;
        let n2 = self.norm2[slot] as f64;
        let dot = dot_i8(&qc.codes, c) as f64;
        let d2 = qc.scale * qc.scale * qc.norm2 + s * s * n2 - 2.0 * qc.scale * s * dot;
        let d = d2.max(0.0).sqrt();
        let e = qc.err + self.err[slot] as f64 + ROUNDING * (qc.norm + s * n2.sqrt());
        ((d - e).max(0.0), d + e)
    }

    /// A deterministic interval for ‖q − x_slot‖.
    #[inline]
    pub fn bounds(&self, qc: &Code, slot: usize) -> Result<(f64, f64)> {
        let row = self.codes.row(slot)?;
        Ok(self.bounds_in(qc, slot, &row))
    }

    /// Scan `slots`: the k smallest upper bounds (ascending) and every slot whose lower bound was
    /// not above the k-th upper bound at the time it was seen, as (lower bound, slot). A caller
    /// merging several scans takes the k-th smallest upper bound over all of them as the
    /// threshold and re-ranks the candidates at or below it exactly. Slots in ascending order
    /// read each page once.
    pub fn scan(&self, qc: &Code, slots: &[u32], k: usize) -> Result<(Vec<(f64, u32)>, Vec<(f64, u32)>)> {
        let mut top: Vec<(f64, u32)> = Vec::with_capacity(k + 1);
        let mut cands: Vec<(f64, u32)> = Vec::new();
        let mut compact_at = 4 * k + 1024;
        let mut tau = f64::INFINITY;
        let mut page = usize::MAX;
        let mut view = None;
        for &s in slots {
            let (p, off) = self.codes.locate(s as usize);
            if p != page {
                view = Some(self.codes.page_seq(p)?);
                page = p;
            }
            let v = view.as_ref().unwrap();
            let (lb, ub) = self.bounds_in(qc, s as usize, &v[off..off + self.dim]);
            if lb > tau {
                continue;
            }
            cands.push((lb, s));
            if top.len() < k || ub < tau {
                let pos = top.partition_point(|x| x.0 <= ub);
                top.insert(pos, (ub, s));
                if top.len() > k {
                    top.pop();
                }
                if top.len() == k {
                    tau = top[k - 1].0;
                }
            }
            if cands.len() >= compact_at {
                cands.retain(|c| c.0 <= tau);
                compact_at = 2 * cands.len() + 4 * k + 1024;
            }
        }
        Ok((top, cands))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ann::l2;
    use crate::store::io::SimIo;

    fn store() -> Arc<Store> {
        Arc::new(Store::create(Arc::new(SimIo::new()), 64).unwrap())
    }

    fn splitmix(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn vectors(n: usize, dim: usize, seed: u64, unit: bool) -> Vec<f32> {
        let mut s = seed;
        let mut out = Vec::with_capacity(n * dim);
        for _ in 0..n {
            let mut v: Vec<f32> = (0..dim).map(|_| (0..4).map(|_| (splitmix(&mut s) >> 40) as f32 / (1u64 << 24) as f32 - 0.5).sum()).collect();
            if unit {
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                v.iter_mut().for_each(|x| *x /= norm);
            }
            out.extend(v);
        }
        out
    }

    #[test]
    fn bounds_contain_the_true_distance() {
        for &(dim, unit) in &[(1usize, false), (7, true), (16, true), (100, false), (1024, true)] {
            let n = 300;
            let vs = vectors(n, dim, dim as u64, unit);
            let mut q8 = Quantized::new(dim, store(), true);
            for i in 0..n {
                q8.push_slot().unwrap();
                q8.set(i, &vs[i * dim..(i + 1) * dim]).unwrap();
            }
            let qs = vectors(5, dim, 99 + dim as u64, unit);
            for q in qs.chunks_exact(dim) {
                let qc = q8.query(q);
                for i in 0..n {
                    let d = l2(q, &vs[i * dim..(i + 1) * dim]) as f64;
                    let (lb, ub) = q8.bounds(&qc, i).unwrap();
                    assert!(lb <= d && d <= ub, "dim {dim}: {lb} ≤ {d} ≤ {ub} fails");
                    if dim >= 100 {
                        // the interval is a few percent of the distance, not a crude one
                        assert!(ub - lb < 0.1 * d + 1e-6, "dim {dim}: interval {} is loose for distance {d}", ub - lb);
                    }
                }
            }
        }
    }

    #[test]
    fn zero_and_identical_vectors_are_bounded_exactly() {
        let dim = 32;
        let mut q8 = Quantized::new(dim, store(), true);
        let zero = vec![0f32; dim];
        let v = vectors(1, dim, 5, true);
        for (i, x) in [&zero[..], &v[..], &v[..]].iter().enumerate() {
            q8.push_slot().unwrap();
            q8.set(i, x).unwrap();
        }
        let qc = q8.query(&v);
        let (lb, ub) = q8.bounds(&qc, 1).unwrap();
        assert!(lb == 0.0 && ub < 0.05, "identical vectors: [{lb}, {ub}]");
        let (lb0, ub0) = q8.bounds(&qc, 0).unwrap();
        assert!(lb0 <= 1.0 && 1.0 <= ub0 && ub0 - lb0 < 0.05, "zero vector: [{lb0}, {ub0}]");
        let q0 = q8.query(&zero);
        let (lb, ub) = q8.bounds(&q0, 0).unwrap();
        assert_eq!((lb, ub), (0.0, 0.0));
    }

    #[test]
    fn scan_threshold_keeps_every_true_member_of_the_top_k() {
        let (dim, n) = (64, 4000);
        let vs = vectors(n, dim, 42, true);
        for keep in [true, false] {
            let st = store();
            let mut q8 = Quantized::new(dim, st.clone(), keep);
            for i in 0..n {
                q8.push_slot().unwrap();
                q8.set(i, &vs[i * dim..(i + 1) * dim]).unwrap();
            }
            // paged mode reads from the store after a checkpoint
            let mut cp = st.checkpoint();
            q8.flush(&mut cp).unwrap();
            let rel = cp.finish(b"s", 1).unwrap();
            st.release(rel);
            let slots: Vec<u32> = (0..n as u32).collect();
            for q in vectors(3, dim, 7, true).chunks_exact(dim) {
                let qc = q8.query(q);
                for k in [1usize, 10, 100] {
                    // two parts, merged the way the exact scan does it
                    let (a, b) = (q8.scan(&qc, &slots[..1500], k).unwrap(), q8.scan(&qc, &slots[1500..], k).unwrap());
                    let mut ubs: Vec<f64> = a.0.iter().chain(&b.0).map(|x| x.0).collect();
                    ubs.sort_by(f64::total_cmp);
                    let tau = ubs[k - 1];
                    let cands: std::collections::HashSet<u32> =
                        a.1.iter().chain(&b.1).filter(|c| c.0 <= tau).map(|c| c.1).collect();
                    let mut exact: Vec<(f64, u32)> = (0..n).map(|i| (l2(q, &vs[i * dim..(i + 1) * dim]) as f64, i as u32)).collect();
                    exact.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
                    for e in &exact[..k] {
                        assert!(cands.contains(&e.1), "k={k}: true neighbour {} at {} not re-ranked (τ {tau})", e.1, e.0);
                    }
                    assert!(cands.len() < n / 4, "k={k}: {} candidates of {n} is hardly a saving", cands.len());
                }
            }
            if !keep {
                assert!(q8.codes.resident_bytes() < crate::store::PAGE, "only the page table");
            }
        }
    }
}

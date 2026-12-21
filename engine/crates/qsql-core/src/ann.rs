//! The approximate index for the dense channel (milestone E2): IVF partitions with 1-bit RaBitQ
//! codes, maintained in the same commits as the data.
//!
//! Every live chunk is a member of exactly one partition. A member stores the RaBitQ code of
//! its residual (vector minus centroid) after a fixed random rotation, plus four floats. At
//! query time the codes give each member's distance with an error bound (Gao and Long, SIGMOD
//! 2024); the exact distance is computed only for members whose lower bound could still enter
//! the top k, so the answer is the exact top k of the members scanned unless a bound fails,
//! which the confidence parameter makes rare (see EPS0). A partition that grows past MAX_PART is
//! split by 2-means, and vectors are then reassigned between the two halves and their nearest
//! neighbours (SPFresh's LIRE); one that shrinks below MIN_PART is merged into its neighbours.
//! Centroids stay fixed between splits, so a member's code never goes stale.
//!
//! Since E5 a partition's member rows (codes and the four floats) are a blob in the store once
//! a checkpoint wrote them; rows added since are a delta in memory and rows removed are
//! tombstones over the blob, folded in by the next checkpoint. Under a memory budget the blob
//! is read through the store's pool when a search probes the partition; without one it stays
//! in memory once loaded. Centroids and per-slot maps are always in memory. Assignment of new
//! vectors uses a two-level centroid index once there are many partitions.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering as Atomic};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::bitmap::Bitmap;
use crate::calibration::{stops, Step, TIE_TOLERANCE};
use crate::error::{Error, Result};
use crate::int8::Quantized;
use crate::vectors::BySlot;
use crate::store::{BlobRef, Checkpoint, Store};

pub const MAX_PART: usize = 1024;
pub const MIN_PART: usize = 64;
/// Partitions checked for reassignment after a split.
const NEIGHBOURS: usize = 8;
const SPLIT_ITERS: usize = 8;
/// RaBitQ's confidence parameter ε0. The estimator's error is close to normal in units of the
/// bound, so the paper's 1.9 lets about 3% of lower bounds exceed the true distance; 4 makes
/// that about 3 in 100,000 at the price of more exact re-ranks.
const EPS0: f32 = 4.0;
/// Partitions with eligible members probed before the stopping rule may end a search.
pub const MIN_PROBE: usize = 2;
/// Members of the partitions nearest the query over which `local_density` is reported.
const NEAR_MEMBERS: usize = 2 * MAX_PART;
/// Cost model for choosing between the approximate scan and the exact one before either
/// starts, in nanoseconds on the development machine (Ryzen 5 5600, DDR4-3200; measured in
/// README.md). Both paths return correct answers, so a wrong constant costs time, never
/// results, and every plan reports both estimates.
/// Passing over an ineligible member (a bitmap lookup).
const NS_SKIP: f64 = 2.0;
/// Evaluating one eligible member's 1-bit code: per member, plus per rotated dimension.
const NS_CODE_MEMBER: f64 = 6.0;
const NS_CODE_DIM: f64 = 0.055;
/// Eligible members whose 1-bit distance estimates the planner takes, nearest partitions
/// first, to judge the contrast before any vector is read. Members come in insertion order,
/// so the sample mixes the query's cluster with the partition's other members; the judgment
/// therefore uses the k-th estimate only up to PRE_JUDGE (a sharper neighbour than the k-th
/// is still far closer than typical when there is structure, and still typical when there is
/// none), and the scan's own contrast check (FLAT_CHECK, on exact distances) remains.
const PRE_CHECK: usize = 512;
const PRE_JUDGE: usize = 32;
/// The int8 bound of one candidate (random access): fixed, plus per dimension.
const NS_BOUND_FIXED: f64 = 50.0;
const NS_BOUND_DIM: f64 = 0.25;
/// The f32 distance of one candidate (random access).
const NS_F32_FIXED: f64 = 50.0;
const NS_F32_DIM: f64 = 0.35;
/// A streaming int8 exact scan, per dimension: bound by compute on one thread, by memory
/// bandwidth (about 35 GB/s) on several.
const NS_EXACT_DIM_THREAD: f64 = 0.26;
const NS_EXACT_DIM_MEMORY: f64 = 0.035;
/// Starting one scan thread (std::thread::scope creates OS threads for every scan).
const NS_THREAD: f64 = 30_000.0;
/// Fixed cost of an approximate search per rotated dimension: rotating the query and building
/// the lookup table are both linear in it (about 46 µs at 1024).
const NS_ANN_FIXED_PER_DP: f64 = 45.0;
/// Under a memory budget, every byte a scan reads may come through the page pool instead of
/// memory: the measured cost of streaming the int8 copy through a cold pool (E5 README).
const NS_POOL_BYTE: f64 = 0.5;
/// The geometric recall estimate considers this share of the partitions nearest the query
/// (Quake's f_M), and at least this many beyond the ones scanned.
const GEOM_FRACTION: f64 = 0.1;
const GEOM_EXTRA: usize = 8;
/// Survivors of the 1-bit bound and f32 re-ranks per eligible member scanned, assumed until
/// searches have been measured; afterwards a moving average of what searches observed.
const INITIAL_BOUNDED_RATE: f64 = 0.3;
const INITIAL_RERANK_RATE: f64 = 0.1;
pub const RATE_MEMORY: f64 = 0.9;
/// Contrast is the k-th distance over the distance to a typical chunk (see `typical_d2`).
/// Above this, the neighbours are hardly closer than any other chunk: they are scattered,
/// partition order cannot find them early, and the caller answers exactly.
pub const FLAT: f64 = 0.9;
/// The contrast is judged once the top k is full and this many eligible members were scanned
/// (or at the stop, if that comes first).
const FLAT_CHECK: usize = 1024;
pub const NONE: u32 = u32::MAX;
/// With at least this many partitions, new vectors are assigned through the two-level centroid
/// index: √P groups of centroids, each with its radius, and a group is searched only when its
/// centre's distance minus its radius is below the best distance so far, so the answer is the
/// exact nearest centroid. It is rebuilt when the partition count has moved by a tenth.
const COARSE_MIN: usize = 256;
const COARSE_ITERS: usize = 3;

/// Euclidean distance, accumulated in eight lanes so the compiler vectorizes it.
pub fn l2(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (ac, bc) = (a.chunks_exact(8), b.chunks_exact(8));
    let (ar, br) = (ac.remainder(), bc.remainder());
    for (x, y) in ac.zip(bc) {
        for l in 0..8 {
            let d = x[l] - y[l];
            acc[l] += d * d;
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ar.iter().zip(br) {
        let d = x - y;
        s += d * d;
    }
    s.sqrt()
}

pub(crate) fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// In-place fast Walsh-Hadamard transform (unnormalized); `a.len()` is a power of two.
fn fwht(a: &mut [f32]) {
    let n = a.len();
    let mut h = 1;
    while h < n {
        for i in (0..n).step_by(2 * h) {
            for j in i..i + h {
                let (x, y) = (a[j], a[j + h]);
                a[j] = x + y;
                a[j + h] = x - y;
            }
        }
        h *= 2;
    }
}

/// A fixed pseudo-random orthogonal map from `dim` to `dp` dimensions: zero-pad to a power of
/// two, then three rounds of random sign flips and a normalized Hadamard transform.
struct Rotation {
    dim: usize,
    dp: usize,
    signs: [Vec<f32>; 3],
    scale: f32,
}

impl Rotation {
    fn new(dim: usize, seed: u64) -> Self {
        let dp = dim.next_power_of_two().max(64);
        let mut s = seed;
        let mut signs = || (0..dp).map(|_| if splitmix(&mut s) & 1 == 0 { 1.0 } else { -1.0 }).collect::<Vec<f32>>();
        let signs = [signs(), signs(), signs()];
        Rotation { dim, dp, signs, scale: (dp as f32).powf(-1.5) }
    }

    fn apply(&self, x: &[f32], out: &mut [f32]) {
        out[..self.dim].copy_from_slice(x);
        out[self.dim..].fill(0.0);
        for signs in &self.signs {
            for (v, s) in out.iter_mut().zip(signs) {
                *v *= s;
            }
            fwht(out);
        }
        for v in out.iter_mut() {
            *v *= self.scale;
        }
    }
}

/// Member rows of a partition: slot, `words` code words, and four floats each.
#[derive(Default, Clone)]
struct Body {
    members: Vec<u32>,
    codes: Vec<u64>,
    /// ‖v − c‖.
    norm: Vec<f32>,
    /// 1 / ⟨x̄, o′⟩, the code's inner product with the rotated unit residual.
    inv_ip: Vec<f32>,
    /// The estimator's error bound for this member: √(1 − ⟨x̄, o′⟩²) / ⟨x̄, o′⟩ · ε0 / √(dp − 1).
    err: Vec<f32>,
    /// Σ of `rot` over the member's set bits.
    cdot: Vec<f32>,
}

impl Body {
    fn len(&self) -> usize {
        self.members.len()
    }

    fn push(&mut self, slot: u32, c: &Code) {
        self.members.push(slot);
        self.codes.extend_from_slice(&c.words);
        self.norm.push(c.norm);
        self.inv_ip.push(c.inv_ip);
        self.err.push(c.err);
        self.cdot.push(c.cdot);
    }

    fn push_row(&mut self, other: &Body, i: usize, words: usize) {
        self.members.push(other.members[i]);
        self.codes.extend_from_slice(&other.codes[i * words..(i + 1) * words]);
        self.norm.push(other.norm[i]);
        self.inv_ip.push(other.inv_ip[i]);
        self.err.push(other.err[i]);
        self.cdot.push(other.cdot[i]);
    }

    /// Remove row `i` by moving the last row into it; returns the slot moved there, if any.
    fn swap_remove(&mut self, i: usize, words: usize) -> Option<u32> {
        let last = self.members.len() - 1;
        self.members.swap_remove(i);
        self.norm.swap_remove(i);
        self.inv_ip.swap_remove(i);
        self.err.swap_remove(i);
        self.cdot.swap_remove(i);
        if i != last {
            self.codes.copy_within(last * words..(last + 1) * words, i * words);
        }
        self.codes.truncate(last * words);
        (i != last).then(|| self.members[i])
    }

    fn encode(&self, words: usize) -> Vec<u8> {
        let n = self.members.len();
        let mut out = Vec::with_capacity(4 + n * (4 + words * 8 + 16));
        out.extend_from_slice(&(n as u32).to_le_bytes());
        for m in &self.members {
            out.extend_from_slice(&m.to_le_bytes());
        }
        for w in &self.codes {
            out.extend_from_slice(&w.to_le_bytes());
        }
        for v in [&self.norm, &self.inv_ip, &self.err, &self.cdot] {
            for x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        out
    }

    fn decode(b: &[u8], words: usize) -> Result<Body> {
        let bad = || Error::Corrupt("partition body".into(), "truncated".into());
        if b.len() < 4 {
            return Err(bad());
        }
        let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        if b.len() != 4 + n * (4 + words * 8 + 16) {
            return Err(bad());
        }
        let mut at = 4;
        let mut u32s = |k: usize| {
            let v: Vec<u32> = b[at..at + 4 * k].chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
            at += 4 * k;
            v
        };
        let members = u32s(n);
        let codes: Vec<u64> = b[at..at + 8 * n * words].chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        at += 8 * n * words;
        let mut f32s = |k: usize| {
            let v: Vec<f32> = b[at..at + 4 * k].chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
            at += 4 * k;
            v
        };
        let norm = f32s(n);
        let inv_ip = f32s(n);
        let err = f32s(n);
        let cdot = f32s(n);
        Ok(Body { members, codes, norm, inv_ip, err, cdot })
    }
}

struct Partition {
    centroid: Vec<f32>,
    /// The rotated centroid and the sum of its coordinates.
    rot: Vec<f32>,
    rot_sum: f32,
    /// Largest member norm: no member is farther than this from the centroid (exact after a
    /// checkpoint; removals leave it loose).
    radius: f32,
    /// Σ norm² over live members. Each square is rounded to f32, so unless norms within a
    /// partition differ by a factor of several hundred, the f64 sum is exact and independent
    /// of the order of inserts and removals.
    norm2: f64,
    /// The checkpointed rows and their count.
    blob: BlobRef,
    blob_rows: u32,
    /// Tombstoned rows of the blob.
    dead: Bitmap,
    n_dead: u32,
    /// Rows added since the checkpoint.
    delta: Body,
    /// The blob's rows, loaded; kept only without a memory budget.
    cache: OnceLock<Arc<Body>>,
}

impl Partition {
    fn len(&self) -> usize {
        self.blob_rows as usize - self.n_dead as usize + self.delta.len()
    }

    fn is_dirty(&self) -> bool {
        self.n_dead > 0 || !self.delta.members.is_empty() || (self.blob.is_none() && self.blob_rows > 0)
    }
}

struct Code {
    words: Vec<u64>,
    norm: f32,
    inv_ip: f32,
    err: f32,
    cdot: f32,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct AnnStats {
    pub splits: u64,
    pub merges: u64,
    pub moves: u64,
}

#[derive(Clone, Debug, Default)]
pub struct AnnResult {
    /// (slot, exact distance), best first.
    pub hits: Vec<(u32, f64)>,
    pub partitions: usize,
    pub probed: usize,
    pub members_scanned: usize,
    pub eligible_scanned: usize,
    /// Survivors of the 1-bit bound whose int8 bound was evaluated.
    pub bounded: usize,
    /// Survivors of both bounds whose f32 vector was read.
    pub reranked: usize,
    /// Every partition holding an eligible member was scanned.
    pub complete: bool,
    /// No unscanned partition can hold a chunk closer than the k-th result.
    pub certified: bool,
    /// Eligible members scanned up to the last partition that contributed to the top k.
    pub last_contribution: usize,
    /// k-th distance over the distance to a typical chunk.
    pub contrast: f64,
    /// `contrast` was above FLAT, so the search gave up.
    pub flat: bool,
    /// Quake's geometric recall estimate at the stop (see `geometric_recall`).
    pub geometric: f64,
    /// Probe position of each scanned partition, for explaining a miss.
    pub probe_rank: BTreeMap<u32, usize>,
}

/// The vectors a search re-ranks with: the f32 vectors, their int8 copy and the chunk ids
/// that break ties.
pub struct Data<'a> {
    pub vectors: &'a dyn BySlot,
    pub q8: &'a Quantized,
    pub id: &'a dyn Fn(u32) -> String,
}

/// What the planner learns before any vector is read: the partitions in centroid order, how
/// far down that order a scan must go before its stopping rule can end it, and what the two
/// ways of answering are estimated to cost.
pub struct ScanPlan {
    /// (distance to centroid, partition), nearest first.
    pub order: Vec<(f32, u32)>,
    /// Members, eligible members and partitions in the prefix of `order` the scan is expected
    /// to cover: the shortest prefix holding the expected reads in eligible members (and MIN_PROBE
    /// partitions), or less if the prefix pass stopped because the exact scan was already
    /// cheaper.
    pub prefix_members: usize,
    pub prefix_eligible: usize,
    pub prefix_parts: usize,
    /// Eligible fraction among the first NEAR_MEMBERS members, over the selectivity: how much
    /// rarer eligible chunks are near the query than overall.
    pub local_density: f64,
    /// Estimated nanoseconds of the approximate scan (a lower bound if the prefix pass stopped
    /// early) and of the exact scan.
    pub ann_ns: f64,
    pub exact_ns: f64,
    /// The k-th smallest 1-bit distance estimate among the first PRE_CHECK eligible members,
    /// over the typical distance (see `typical_d2`): the contrast judged from codes alone.
    /// None when fewer than k eligible members were seen.
    pub pre_contrast: Option<f64>,
    /// The rotated query's lookup table and coordinate sum, and the typical squared distance,
    /// computed once here and reused by the scan (empty when the plan ended early).
    lut: Vec<f32>,
    rq_sum: f32,
    typical: f64,
    /// The pieces of `ann_ns`, for `Ivf::reprice`: the fixed cost, the cost per eligible member
    /// scanned, and the eligible members the walk was asked to cover.
    fixed_ns: f64,
    per_eligible_ns: f64,
    need: usize,
}

impl ScanPlan {
    /// The approximate scan is estimated to be cheaper and the neighbours look closer than
    /// typical chunks, so partition order can find them.
    pub fn prefers_ann(&self) -> bool {
        self.ann_ns < self.exact_ns && !self.looks_flat()
    }

    pub fn looks_flat(&self) -> bool {
        self.pre_contrast.is_some_and(|c| c > FLAT)
    }
}

pub fn load_rate(a: &AtomicU64) -> f64 {
    f64::from_bits(a.load(Atomic::Relaxed))
}

pub fn update_rate(a: &AtomicU64, observed: f64) {
    let old = load_rate(a);
    a.store((RATE_MEMORY * old + (1.0 - RATE_MEMORY) * observed).to_bits(), Atomic::Relaxed);
}

/// The top k by (distance, chunk id), best first.
struct TopK<'a> {
    k: usize,
    items: Vec<(f64, u32)>,
    id: &'a dyn Fn(u32) -> String,
}

fn less(id: &dyn Fn(u32) -> String, a: (f64, u32), b: (f64, u32)) -> bool {
    match a.0.total_cmp(&b.0) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => a.1 == b.1 || id(a.1) < id(b.1),
    }
}

impl TopK<'_> {
    fn full(&self) -> bool {
        self.items.len() >= self.k
    }

    fn worst(&self) -> f64 {
        if self.full() {
            self.items.last().map_or(f64::INFINITY, |x| x.0)
        } else {
            f64::INFINITY
        }
    }

    fn offer(&mut self, d: f64, s: u32) -> bool {
        if self.k == 0 || (self.full() && !less(self.id, (d, s), self.items[self.items.len() - 1])) {
            return false;
        }
        let id = self.id;
        let pos = self.items.partition_point(|&x| less(id, x, (d, s)));
        self.items.insert(pos, (d, s));
        self.items.truncate(self.k);
        true
    }
}

/// The two-level centroid index for assigning new vectors.
#[derive(Clone, Serialize, Deserialize)]
struct Coarse {
    centers: Vec<f32>,
    groups: Vec<Vec<u32>>,
    /// The largest distance from a group's centre to one of its centroids.
    radii: Vec<f32>,
    /// Partitions the groups describe; a partition created or replaced since the build is
    /// searched directly.
    covered: Vec<bool>,
    built_for: usize,
}

/// What a checkpoint records about one partition.
#[derive(Clone, Serialize, Deserialize)]
pub struct PartMeta {
    centroid: Vec<f32>,
    radius: f32,
    norm2: f64,
    blob: BlobRef,
    rows: u32,
}

/// What a checkpoint records about the index (bodies are blobs of their own).
#[derive(Clone, Serialize, Deserialize)]
pub struct IvfMeta {
    parts: Vec<Option<PartMeta>>,
    slot_part: Vec<u32>,
    slot_pos: Vec<u32>,
    slot_norm: Vec<f32>,
    stats: AnnStats,
    bounded_rate: f64,
    rerank_rate: f64,
    coarse: Option<Coarse>,
}

pub struct Ivf {
    dim: usize,
    dp: usize,
    words: usize,
    err_scale: f32,
    rot: Rotation,
    parts: Vec<Option<Partition>>,
    free: Vec<u32>,
    slot_part: Vec<u32>,
    slot_pos: Vec<u32>,
    /// ‖v − c‖ of every slot (what a removal needs without reading the partition's rows).
    slot_norm: Vec<f32>,
    coarse: Option<Coarse>,
    /// Bodies of partitions that were split or merged away, released by the next checkpoint.
    freed: Vec<BlobRef>,
    pub stats: AnnStats,
    /// Moving averages of 1-bit survivors and f32 re-ranks per eligible member scanned (f64
    /// bits), fed to the cost model; a lost update under concurrent searches is harmless.
    bounded_rate: AtomicU64,
    rerank_rate: AtomicU64,
    store: Arc<Store>,
    keep: bool,
}

impl Ivf {
    pub fn new(dim: usize, seed: u64, store: Arc<Store>, keep: bool) -> Self {
        let rot = Rotation::new(dim, seed);
        let dp = rot.dp;
        Ivf {
            dim,
            dp,
            words: dp / 64,
            err_scale: EPS0 / ((dp - 1) as f32).sqrt(),
            rot,
            parts: Vec::new(),
            free: Vec::new(),
            slot_part: Vec::new(),
            slot_pos: Vec::new(),
            slot_norm: Vec::new(),
            coarse: None,
            freed: Vec::new(),
            stats: AnnStats::default(),
            bounded_rate: AtomicU64::new(INITIAL_BOUNDED_RATE.to_bits()),
            rerank_rate: AtomicU64::new(INITIAL_RERANK_RATE.to_bits()),
            store,
            keep,
        }
    }

    pub fn restore(dim: usize, seed: u64, store: Arc<Store>, keep: bool, m: IvfMeta) -> Self {
        let mut ivf = Self::new(dim, seed, store, keep);
        ivf.parts = m
            .parts
            .into_iter()
            .map(|p| {
                p.map(|p| {
                    let mut part = ivf.new_part(p.centroid);
                    part.radius = p.radius;
                    part.norm2 = p.norm2;
                    part.blob = p.blob;
                    part.blob_rows = p.rows;
                    part.dead = Bitmap::new(p.rows as usize);
                    part
                })
            })
            .collect();
        ivf.free = (0..ivf.parts.len() as u32).rev().filter(|&p| ivf.parts[p as usize].is_none()).collect();
        ivf.slot_part = m.slot_part;
        ivf.slot_pos = m.slot_pos;
        ivf.slot_norm = m.slot_norm;
        ivf.stats = m.stats;
        ivf.bounded_rate = AtomicU64::new(m.bounded_rate.to_bits());
        ivf.rerank_rate = AtomicU64::new(m.rerank_rate.to_bits());
        ivf.coarse = m.coarse;
        ivf
    }

    /// The index as a checkpoint records it; call after `flush`.
    pub fn meta(&self) -> IvfMeta {
        IvfMeta {
            parts: self
                .parts
                .iter()
                .map(|p| p.as_ref().map(|p| PartMeta { centroid: p.centroid.clone(), radius: p.radius, norm2: p.norm2, blob: p.blob, rows: p.blob_rows }))
                .collect(),
            slot_part: self.slot_part.clone(),
            slot_pos: self.slot_pos.clone(),
            slot_norm: self.slot_norm.clone(),
            stats: self.stats,
            bounded_rate: load_rate(&self.bounded_rate),
            rerank_rate: load_rate(&self.rerank_rate),
            coarse: self.coarse.clone(),
        }
    }

    /// Write every changed partition's rows as a new blob (tombstones dropped, delta folded
    /// in) and release the old ones.
    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for blob in std::mem::take(&mut self.freed) {
            cp.release_blob(blob);
        }
        let words = self.words;
        let keep = self.keep;
        for pid in 0..self.parts.len() {
            let dirty = self.parts[pid].as_ref().is_some_and(Partition::is_dirty);
            if !dirty {
                continue;
            }
            let body = self.materialize(pid as u32)?;
            let p = self.parts[pid].as_mut().unwrap();
            let new = cp.blob(&body.encode(words))?;
            cp.release_blob(p.blob);
            p.blob = new;
            p.blob_rows = body.len() as u32;
            p.dead = Bitmap::new(body.len());
            p.n_dead = 0;
            p.delta = Body::default();
            p.radius = body.norm.iter().copied().fold(0.0, f32::max);
            p.cache = OnceLock::new();
            for (i, &s) in body.members.iter().enumerate() {
                self.slot_pos[s as usize] = i as u32;
            }
            if keep {
                let _ = p.cache.set(Arc::new(body));
            }
        }
        if cp.compacting() {
            for p in self.parts.iter_mut().flatten() {
                p.blob = cp.settle_blob(p.blob)?;
            }
        }
        Ok(())
    }

    /// Give every partition's rows back to the store (the index is being dropped).
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        for blob in std::mem::take(&mut self.freed) {
            cp.release_blob(blob);
        }
        for p in self.parts.iter_mut().flatten() {
            cp.release_blob(p.blob);
            p.blob = BlobRef::NONE;
        }
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        if !keep {
            for p in self.parts.iter_mut().flatten() {
                p.cache = OnceLock::new();
            }
        }
    }

    /// Bytes of partition rows held in memory (deltas and loaded bodies).
    pub fn row_bytes(&self) -> usize {
        let row = 4 + self.words * 8 + 16;
        self.parts.iter().flatten().map(|p| (p.delta.len() + p.cache.get().map_or(0, |b| b.len())) * row).sum::<usize>()
    }

    /// Bytes of the index in memory: the rows held plus the per-slot maps.
    pub fn resident_bytes(&self) -> usize {
        let centroids = self.partitions() * (self.dim * 4 + 64);
        let coarse = self.coarse.as_ref().map_or(0, |c| c.centers.len() * 4 + c.groups.iter().map(|g| g.len() * 4 + 24).sum::<usize>() + c.radii.len() * 5);
        self.row_bytes() + self.slot_part.len() * 12 + centroids + coarse
    }

    pub fn partitions(&self) -> usize {
        self.parts.iter().flatten().count()
    }

    pub fn part_of(&self, slot: u32) -> u32 {
        self.slot_part.get(slot as usize).copied().unwrap_or(NONE)
    }

    pub fn centroid(&self, pid: u32) -> Option<&[f32]> {
        self.parts.get(pid as usize)?.as_ref().map(|p| p.centroid.as_slice())
    }

    /// (members, largest partition), for status.
    pub fn sizes(&self) -> (usize, usize) {
        let sizes = self.parts.iter().flatten().map(Partition::len);
        sizes.fold((0, 0), |(n, m), s| (n + s, m.max(s)))
    }

    fn new_part(&self, centroid: Vec<f32>) -> Partition {
        let mut rot = vec![0f32; self.dp];
        self.rot.apply(&centroid, &mut rot);
        let rot_sum = rot.iter().sum();
        Partition {
            centroid,
            rot,
            rot_sum,
            radius: 0.0,
            norm2: 0.0,
            blob: BlobRef::NONE,
            blob_rows: 0,
            dead: Bitmap::new(0),
            n_dead: 0,
            delta: Body::default(),
            cache: OnceLock::new(),
        }
    }

    fn add_part(&mut self, centroid: Vec<f32>) -> u32 {
        let p = self.new_part(centroid);
        let pid = match self.free.pop() {
            Some(pid) => pid,
            None => {
                self.parts.push(None);
                (self.parts.len() - 1) as u32
            }
        };
        self.parts[pid as usize] = Some(p);
        self.uncover(pid);
        pid
    }

    /// A partition at `pid` is new or replaced: the two-level index must search it directly.
    fn uncover(&mut self, pid: u32) {
        if let Some(c) = self.coarse.as_mut() {
            if let Some(v) = c.covered.get_mut(pid as usize) {
                *v = false;
            }
        }
    }

    fn encode(&self, p: &Partition, v: &[f32]) -> Code {
        let r: Vec<f32> = v.iter().zip(&p.centroid).map(|(a, b)| a - b).collect();
        let norm = r.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>().sqrt() as f32;
        let mut words = vec![0u64; self.words];
        if norm == 0.0 {
            return Code { words, norm, inv_ip: 1.0, err: 0.0, cdot: 0.0 };
        }
        let mut o = vec![0f32; self.dp];
        self.rot.apply(&r, &mut o);
        let (mut abs_sum, mut cdot) = (0f64, 0f64);
        for (i, &x) in o.iter().enumerate() {
            abs_sum += x.abs() as f64;
            if x > 0.0 {
                words[i / 64] |= 1 << (i % 64);
                cdot += p.rot[i] as f64;
            }
        }
        let ip = ((abs_sum / norm as f64) / (self.dp as f64).sqrt()).clamp(1e-6, 1.0) as f32;
        let err = (1.0 - ip * ip).max(0.0).sqrt() / ip * self.err_scale;
        Code { words, norm, inv_ip: 1.0 / ip, err, cdot: cdot as f32 }
    }

    fn ensure_slot(&mut self, slot: u32) {
        let need = slot as usize + 1;
        if self.slot_part.len() < need {
            self.slot_part.resize(need, NONE);
            self.slot_pos.resize(need, 0);
            self.slot_norm.resize(need, 0.0);
        }
    }

    fn insert_into(&mut self, pid: u32, slot: u32, v: &[f32]) {
        self.ensure_slot(slot);
        let code = {
            let p = self.parts[pid as usize].as_ref().expect("partition exists");
            self.encode(p, v)
        };
        let p = self.parts[pid as usize].as_mut().expect("partition exists");
        self.slot_part[slot as usize] = pid;
        self.slot_pos[slot as usize] = p.blob_rows + p.delta.len() as u32;
        self.slot_norm[slot as usize] = code.norm;
        p.radius = p.radius.max(code.norm);
        p.norm2 += (code.norm * code.norm) as f64;
        p.delta.push(slot, &code);
    }

    /// The blob's rows: from the cache, or read from the store (and cached without a budget).
    fn body(&self, p: &Partition) -> Result<Option<Arc<Body>>> {
        if p.blob.is_none() {
            return Ok(None);
        }
        if let Some(b) = p.cache.get() {
            return Ok(Some(b.clone()));
        }
        let body = Arc::new(Body::decode(&self.store.read_blob(p.blob)?, self.words)?);
        if self.keep {
            let _ = p.cache.set(body.clone());
            return Ok(Some(p.cache.get().unwrap().clone()));
        }
        Ok(Some(body))
    }

    /// Every live row of partition `pid`: slot, codes, norm, 1/ip, error bound, cdot.
    fn visit(&self, p: &Partition, mut f: impl FnMut(u32, &[u64], f32, f32, f32, f32)) -> Result<()> {
        let w = self.words;
        if let Some(b) = self.body(p)? {
            for i in 0..b.len() {
                if p.dead.get(i) {
                    continue;
                }
                f(b.members[i], &b.codes[i * w..(i + 1) * w], b.norm[i], b.inv_ip[i], b.err[i], b.cdot[i]);
            }
        }
        let d = &p.delta;
        for i in 0..d.len() {
            f(d.members[i], &d.codes[i * w..(i + 1) * w], d.norm[i], d.inv_ip[i], d.err[i], d.cdot[i]);
        }
        Ok(())
    }

    /// The live rows of partition `pid` as one body.
    fn materialize(&self, pid: u32) -> Result<Body> {
        let p = self.parts[pid as usize].as_ref().expect("partition exists");
        let mut out = Body::default();
        if let Some(b) = self.body(p)? {
            for i in 0..b.len() {
                if !p.dead.get(i) {
                    out.push_row(&b, i, self.words);
                }
            }
        }
        for i in 0..p.delta.len() {
            out.push_row(&p.delta, i, self.words);
        }
        Ok(out)
    }

    /// Live members of partition `pid`.
    fn members(&self, pid: u32) -> Result<Vec<u32>> {
        let p = self.parts[pid as usize].as_ref().expect("partition exists");
        let mut out = Vec::with_capacity(p.len());
        if let Some(b) = self.body(p)? {
            out.extend(b.members.iter().enumerate().filter(|(i, _)| !p.dead.get(*i)).map(|(_, &s)| s));
        }
        out.extend_from_slice(&p.delta.members);
        Ok(out)
    }

    fn rebuild_coarse(&mut self) {
        let live: Vec<u32> = (0..self.parts.len() as u32).filter(|&p| self.parts[p as usize].is_some()).collect();
        let n = live.len();
        if n < COARSE_MIN {
            self.coarse = None;
            return;
        }
        let g = (n as f64).sqrt().ceil() as usize;
        let dim = self.dim;
        let cen = |pid: u32| self.parts[pid as usize].as_ref().unwrap().centroid.as_slice();
        let mut centers: Vec<f32> = (0..g).flat_map(|i| cen(live[i * n / g]).to_vec()).collect();
        let mut assign = vec![0usize; n];
        for _ in 0..COARSE_ITERS {
            for (i, &pid) in live.iter().enumerate() {
                let v = cen(pid);
                let mut best = (f32::INFINITY, 0usize);
                for c in 0..g {
                    let d = l2(v, &centers[c * dim..(c + 1) * dim]);
                    if d < best.0 {
                        best = (d, c);
                    }
                }
                assign[i] = best.1;
            }
            for c in 0..g {
                if let Some(m) = mean(live.iter().zip(&assign).filter(|x| *x.1 == c).map(|x| cen(*x.0)), dim) {
                    centers[c * dim..(c + 1) * dim].copy_from_slice(&m);
                }
            }
        }
        let mut groups = vec![Vec::new(); g];
        let mut radii = vec![0f32; g];
        for (i, &pid) in live.iter().enumerate() {
            let c = assign[i];
            groups[c].push(pid);
            radii[c] = radii[c].max(l2(cen(pid), &centers[c * dim..(c + 1) * dim]));
        }
        let mut covered = vec![false; self.parts.len()];
        for &pid in &live {
            covered[pid as usize] = true;
        }
        self.coarse = Some(Coarse { centers, groups, radii, covered, built_for: n });
    }

    fn coarse_is_stale(&self) -> bool {
        let n = self.partitions();
        match &self.coarse {
            None => n >= COARSE_MIN,
            Some(c) => n < COARSE_MIN || (n as f64 - c.built_for as f64).abs() > 0.1 * c.built_for as f64,
        }
    }

    /// The partition whose centroid is nearest to `v` (lowest id on ties); through the
    /// two-level index when there is one.
    pub fn nearest(&self, v: &[f32]) -> Option<u32> {
        let dim = self.dim;
        let mut best: Option<(f32, u32)> = None;
        let consider = |best: &mut Option<(f32, u32)>, pid: u32| {
            if let Some(p) = self.parts[pid as usize].as_ref() {
                let d = l2(v, &p.centroid);
                if best.is_none_or(|(bd, bp)| d < bd || (d == bd && pid < bp)) {
                    *best = Some((d, pid));
                }
            }
        };
        match &self.coarse {
            Some(c) if !c.groups.is_empty() => {
                let mut gs: Vec<(f32, usize)> = (0..c.groups.len()).map(|g| (l2(v, &c.centers[g * dim..(g + 1) * dim]), g)).collect();
                gs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                for &(dg, g) in &gs {
                    // no centroid of the group is nearer than dg − radius
                    if best.is_some_and(|(bd, _)| dg - c.radii[g] > bd) {
                        continue;
                    }
                    for &pid in &c.groups[g] {
                        consider(&mut best, pid);
                    }
                }
                for pid in 0..self.parts.len() {
                    if !c.covered.get(pid).copied().unwrap_or(false) {
                        consider(&mut best, pid as u32);
                    }
                }
            }
            _ => {
                for pid in 0..self.parts.len() as u32 {
                    consider(&mut best, pid);
                }
            }
        }
        best.map(|b| b.1)
    }

    /// Add a live slot. `hint` is the partition chosen at commit time; without a usable hint
    /// the nearest partition is used.
    pub fn insert(&mut self, slot: u32, hint: u32, v: &[f32]) {
        let pid = if self.parts.get(hint as usize).is_some_and(|p| p.is_some()) {
            hint
        } else {
            match self.nearest(v) {
                Some(pid) => pid,
                None => self.add_part(v.to_vec()),
            }
        };
        self.insert_into(pid, slot, v);
    }

    pub fn remove(&mut self, slot: u32) {
        let pid = self.part_of(slot);
        if pid == NONE {
            return;
        }
        let pos = self.slot_pos[slot as usize] as usize;
        let w = self.words;
        let gone = self.slot_norm[slot as usize];
        let p = self.parts[pid as usize].as_mut().expect("member's partition exists");
        if pos < p.blob_rows as usize {
            if !p.dead.get(pos) {
                p.dead.set(pos);
                p.n_dead += 1;
            }
        } else {
            let i = pos - p.blob_rows as usize;
            if let Some(moved) = p.delta.swap_remove(i, w) {
                self.slot_pos[moved as usize] = pos as u32;
            }
        }
        p.norm2 = if p.len() == 0 { 0.0 } else { p.norm2 - (gone * gone) as f64 };
        self.slot_part[slot as usize] = NONE;
    }

    fn move_member(&mut self, slot: u32, to: u32, vectors: &dyn BySlot) -> Result<()> {
        self.remove(slot);
        let v = vectors.row(slot as usize)?;
        self.insert_into(to, slot, &v);
        self.stats.moves += 1;
        Ok(())
    }

    /// Split oversized partitions and merge undersized ones, at most `budget` operations;
    /// then refresh the two-level centroid index if the partition count moved enough.
    pub fn maintain(&mut self, vectors: &dyn BySlot, id: &dyn Fn(u32) -> String, budget: usize) -> Result<usize> {
        let mut done = 0;
        while done < budget {
            let size = |p: &Option<Partition>| p.as_ref().map(Partition::len);
            let over = self.parts.iter().enumerate().filter_map(|(i, p)| size(p).filter(|&n| n > MAX_PART).map(|n| (n, i))).max();
            if let Some((_, pid)) = over {
                self.split(pid as u32, vectors, id)?;
                done += 1;
                continue;
            }
            if self.partitions() > 1 {
                let under = self.parts.iter().enumerate().filter_map(|(i, p)| size(p).filter(|&n| n < MIN_PART).map(|n| (n, i))).min();
                if let Some((_, pid)) = under {
                    self.merge(pid as u32, vectors)?;
                    done += 1;
                    continue;
                }
            }
            break;
        }
        if self.coarse_is_stale() {
            self.rebuild_coarse();
        }
        Ok(done)
    }

    /// Take a partition out, giving back its live rows.
    fn take_part(&mut self, pid: u32) -> Result<(Partition, Body)> {
        let body = self.materialize(pid)?;
        let old = self.parts[pid as usize].take().expect("partition exists");
        if !old.blob.is_none() {
            self.freed.push(old.blob);
        }
        for &m in &body.members {
            self.slot_part[m as usize] = NONE;
        }
        Ok((old, body))
    }

    fn split(&mut self, pid: u32, vectors: &dyn BySlot, id: &dyn Fn(u32) -> String) -> Result<()> {
        let dim = self.dim;
        let (old, body) = self.take_part(pid)?;
        let mut members = body.members.clone();
        members.sort_by_cached_key(|&m| id(m));
        let n = members.len();
        // the members' vectors, read once
        let mut vs: Vec<f32> = Vec::with_capacity(n * dim);
        for &m in &members {
            vs.extend_from_slice(&vectors.row(m as usize)?);
        }
        let vec = |i: usize| &vs[i * dim..(i + 1) * dim];

        // 2-means seeded with the member farthest from the centroid and the one farthest from it
        let far = |from: &[f32]| (0..n).fold((0usize, -1f32), |b, i| {
            let d = l2(vec(i), from);
            if d > b.1 { (i, d) } else { b }
        });
        let (a0, _) = far(&old.centroid);
        let (b0, _) = far(vec(a0));
        let (mut ca, mut cb) = (vec(a0).to_vec(), vec(b0).to_vec());
        let mut to_b = vec![false; n];
        for it in 0..SPLIT_ITERS {
            let mut changed = false;
            for (i, tb) in to_b.iter_mut().enumerate() {
                let b = l2(vec(i), &cb) < l2(vec(i), &ca);
                changed |= b != *tb;
                *tb = b;
            }
            ca = mean((0..n).filter(|&i| !to_b[i]).map(vec), dim).unwrap_or(ca);
            cb = mean((0..n).filter(|&i| to_b[i]).map(vec), dim).unwrap_or(cb);
            if !changed && it > 0 {
                break;
            }
        }
        let nb = to_b.iter().filter(|b| **b).count();
        if nb < MIN_PART || n - nb < MIN_PART {
            // too lopsided: split at the median projection onto the axis between the means
            let axis: Vec<f32> = ca.iter().zip(&cb).map(|(a, b)| b - a).collect();
            let mut order: Vec<(f32, usize)> = (0..n).map(|i| (dot(vec(i), &axis), i)).collect();
            order.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
            to_b = vec![false; n];
            for &(_, i) in &order[n / 2..] {
                to_b[i] = true;
            }
            ca = mean((0..n).filter(|&i| !to_b[i]).map(vec), dim).unwrap_or(ca);
            cb = mean((0..n).filter(|&i| to_b[i]).map(vec), dim).unwrap_or(cb);
        }

        self.parts[pid as usize] = Some(self.new_part(ca.clone()));
        self.uncover(pid);
        let pid_b = self.add_part(cb.clone());
        for (i, &m) in members.iter().enumerate() {
            self.insert_into(if to_b[i] { pid_b } else { pid }, m, vec(i));
        }

        // LIRE: move vectors that are now closer to another partition's centroid
        let mut near: Vec<(f32, u32)> = self
            .parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.as_ref().map(|p| (l2(&old.centroid, &p.centroid), i as u32)))
            .filter(|&(_, i)| i != pid && i != pid_b)
            .collect();
        near.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        near.truncate(NEIGHBOURS);
        let mut moves = Vec::new();
        for half in [pid, pid_b] {
            let c = &self.parts[half as usize].as_ref().unwrap().centroid;
            for &m in &self.parts[half as usize].as_ref().unwrap().delta.members {
                let i = members.iter().position(|&x| x == m).unwrap();
                let mut best = (l2(vec(i), c), half);
                for &(_, nb) in &near {
                    let d = l2(vec(i), &self.parts[nb as usize].as_ref().unwrap().centroid);
                    if d < best.0 {
                        best = (d, nb);
                    }
                }
                if best.1 != half {
                    moves.push((m, best.1));
                }
            }
        }
        for &(_, nb) in &near {
            let c = self.parts[nb as usize].as_ref().unwrap().centroid.clone();
            for m in self.members(nb)? {
                let v = vectors.row(m as usize)?;
                let own = l2(&v, &c);
                let (da, db) = (l2(&v, &ca), l2(&v, &cb));
                let (d, to) = if db < da { (db, pid_b) } else { (da, pid) };
                if d < own {
                    moves.push((m, to));
                }
            }
        }
        for (m, to) in moves {
            self.move_member(m, to, vectors)?;
        }
        self.stats.splits += 1;
        Ok(())
    }

    fn merge(&mut self, pid: u32, vectors: &dyn BySlot) -> Result<()> {
        let (_, body) = self.take_part(pid)?;
        self.free.push(pid);
        for &m in &body.members {
            let v = vectors.row(m as usize)?;
            let to = self.nearest(&v).expect("another partition exists");
            self.insert_into(to, m, &v);
        }
        self.stats.merges += 1;
        Ok(())
    }

    /// The median, over all members, of the squared distance from the query to a typical
    /// member of the member's partition: δ² + mean norm², where δ is the query's distance to the
    /// centroid. It is computed from every partition rather than from the members scanned,
    /// which sit near the query by construction: when a cluster of neighbours fills the nearest
    /// partitions, their distances say nothing about how much closer the neighbours are than
    /// the rest of the data. `order` holds (δ, partition) for every partition.
    fn typical_d2(&self, order: &[(f32, u32)]) -> f64 {
        let mut t: Vec<(f64, usize)> = order
            .iter()
            .filter_map(|&(delta, pid)| {
                let p = self.parts[pid as usize].as_ref().unwrap();
                let n = p.len();
                (n > 0).then(|| ((delta as f64).powi(2) + p.norm2 / n as f64, n))
            })
            .collect();
        t.sort_by(|a, b| a.0.total_cmp(&b.0));
        let half = t.iter().map(|x| x.1).sum::<usize>() / 2;
        let mut below = 0;
        for (d2, n) in t {
            below += n;
            if below > half {
                return d2;
            }
        }
        0.0
    }

    /// (distance to centroid, partition) for every partition, nearest first.
    fn order(&self, q: &[f32]) -> Vec<(f32, u32)> {
        let mut order: Vec<(f32, u32)> =
            self.parts.iter().enumerate().filter_map(|(i, p)| p.as_ref().map(|p| (l2(q, &p.centroid), i as u32))).collect();
        order.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        order
    }

    /// Decide, before reading any vector, whether an approximate scan or an exact one is the
    /// cheaper way to answer: the up-front cost model that replaces E2's "try the index, fall
    /// back to exact". Partitions are walked in centroid order counting eligible members (a
    /// bitmap lookup each) until the prefix holds `reads` of them: what the caller expects the
    /// scan to read, at least k + patience (the least a scan reads before its stopping rule can
    /// end it) and, once the calibration has measured this kind of search, the share of the
    /// eligible chunks such searches actually scanned. The walk also stops as soon as the
    /// prefix alone costs more than the exact scan. A small eligible set (the MicroNN rule), or
    /// one whose members are rare near the query (an anti-correlated ACL), both come out as
    /// "exact" from the same arithmetic. `threads` is what the exact scan would use and
    /// `exact_rerank_rate` the share of eligible chunks exact scans have lately re-ranked in f32.
    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        q: &[f32],
        k: usize,
        reads: usize,
        selectivity: f64,
        eligible: &Bitmap,
        n_eligible: usize,
        threads: usize,
        exact_rerank_rate: f64,
    ) -> Result<ScanPlan> {
        let dim = self.dim as f64;
        let threads = threads.max(1) as f64;
        // under a budget the int8 copy, the codes and the f32 rows are read through the pool
        let pool = if self.keep { 0.0 } else { NS_POOL_BYTE };
        let f32_ns = NS_F32_FIXED + NS_F32_DIM * dim + pool * 4.0 * dim;
        let exact_ns = n_eligible as f64 * dim * ((NS_EXACT_DIM_THREAD / threads).max(NS_EXACT_DIM_MEMORY) + pool)
            + (threads - 1.0) * NS_THREAD
            + n_eligible as f64 * exact_rerank_rate * f32_ns / threads;
        let code_ns = NS_CODE_MEMBER + NS_CODE_DIM * self.dp as f64 + pool * (4.0 + self.words as f64 * 8.0 + 16.0);
        let per_eligible = code_ns + load_rate(&self.bounded_rate) * (NS_BOUND_FIXED + NS_BOUND_DIM * dim + pool * dim) + load_rate(&self.rerank_rate) * f32_ns;
        let fixed = NS_ANN_FIXED_PER_DP * self.dp as f64;
        let need = reads.max(k);
        // Before ordering partitions, rotating the query or walking anything: if eligible
        // members were spread evenly, how much would the scan cost at least? A tiny or sparse
        // eligible set is answered exactly without paying for the plan itself.
        let members_if_even = if selectivity > 0.0 { need as f64 / selectivity } else { f64::INFINITY };
        let ann_lower = fixed + (members_if_even - need as f64).max(0.0) * NS_SKIP + need as f64 * per_eligible;
        if fixed >= exact_ns || ann_lower >= exact_ns {
            return Ok(ScanPlan {
                order: Vec::new(),
                prefix_members: 0,
                prefix_eligible: 0,
                prefix_parts: 0,
                local_density: 1.0,
                ann_ns: ann_lower,
                exact_ns,
                pre_contrast: None,
                lut: Vec::new(),
                rq_sum: 0.0,
                typical: 0.0,
                fixed_ns: fixed,
                per_eligible_ns: per_eligible,
                need,
            });
        }

        let order = self.order(q);
        let mut rq = vec![0f32; self.dp];
        self.rot.apply(q, &mut rq);
        let rq_sum: f32 = rq.iter().sum();
        let lut = build_lut(&rq);
        let inv_sqrt_dp = 1.0 / (self.dp as f32).sqrt();
        let typical = self.typical_d2(&order);
        let pre_check = PRE_CHECK;
        let k_judge = k.min(PRE_JUDGE);
        let mut est_d2: Vec<f32> = Vec::with_capacity(pre_check);

        let (mut members, mut elig, mut parts) = (0usize, 0usize, 0usize);
        let (mut near, mut near_eligible) = (0usize, 0usize);
        let mut ann_ns = fixed;
        for &(delta, pid) in &order {
            let p = self.parts[pid as usize].as_ref().unwrap();
            let (inv_delta, sall) = if delta > 0.0 { (1.0 / delta, (rq_sum - p.rot_sum) / delta) } else { (0.0, 0.0) };
            let mut n_el = 0usize;
            self.visit(p, |s, codes, n, inv_ip, _err, cdot| {
                if !eligible.get(s as usize) {
                    return;
                }
                n_el += 1;
                if est_d2.len() < pre_check {
                    let est = lb_est(&lut, codes, cdot, inv_ip, inv_delta, sall, inv_sqrt_dp);
                    est_d2.push(n * n + delta * delta - 2.0 * n * delta * est);
                }
            })?;
            members += p.len();
            elig += n_el;
            parts += 1;
            if near < NEAR_MEMBERS {
                near += p.len();
                near_eligible += n_el;
            }
            ann_ns = fixed + (members - elig) as f64 * NS_SKIP + elig as f64 * per_eligible;
            if (elig >= need && parts >= MIN_PROBE) || ann_ns > exact_ns {
                break;
            }
        }
        let pre_contrast = (k_judge > 0 && est_d2.len() >= pre_check.min(4 * k_judge).max(k_judge)).then(|| {
            let (_, kth, _) = est_d2.select_nth_unstable_by(k_judge - 1, f32::total_cmp);
            (kth.max(0.0) as f64).sqrt() / typical.max(1e-12).sqrt()
        });
        let local_density = if near > 0 && selectivity > 0.0 { near_eligible as f64 / near as f64 / selectivity } else { 1.0 };
        Ok(ScanPlan {
            order,
            prefix_members: members,
            prefix_eligible: elig,
            prefix_parts: parts,
            local_density,
            ann_ns,
            exact_ns,
            pre_contrast,
            lut,
            rq_sum,
            typical,
            fixed_ns: fixed,
            per_eligible_ns: per_eligible,
            need,
        })
    }

    /// Re-price `sp` for a scan expected to read `reads` eligible members: the planner first
    /// prices a search as its selectivity class has measured it, and once the walk has judged
    /// the search's contrast, its own kind may scan more (continue the walk) or less (price
    /// that share of the walked prefix).
    pub fn reprice(&self, sp: &mut ScanPlan, k: usize, reads: usize, eligible: &Bitmap) -> Result<()> {
        let need = reads.max(k);
        if sp.order.is_empty() || need == sp.need {
            return Ok(());
        }
        sp.need = need;
        let cost = |members: usize, elig: usize| (members - elig) as f64 * NS_SKIP + elig as f64 * sp.per_eligible_ns;
        if need <= sp.prefix_eligible {
            let share = need as f64 / sp.prefix_eligible.max(1) as f64;
            sp.ann_ns = sp.fixed_ns + share * cost(sp.prefix_members, sp.prefix_eligible);
            return Ok(());
        }
        let (mut members, mut elig, mut parts) = (sp.prefix_members, sp.prefix_eligible, sp.prefix_parts);
        let mut ann_ns = sp.fixed_ns + cost(members, elig);
        for &(_, pid) in &sp.order[parts..] {
            if (elig >= need && parts >= MIN_PROBE) || ann_ns > sp.exact_ns {
                break;
            }
            let p = self.parts[pid as usize].as_ref().unwrap();
            let mut n_el = 0;
            self.visit(p, |s, _, _, _, _, _| n_el += eligible.get(s as usize) as usize)?;
            elig += n_el;
            members += p.len();
            parts += 1;
            ann_ns = sp.fixed_ns + cost(members, elig);
        }
        (sp.prefix_members, sp.prefix_eligible, sp.prefix_parts, sp.ann_ns) = (members, elig, parts, ann_ns);
        Ok(())
    }

    /// Approximate top k over the eligible members.
    ///
    /// Partitions are scanned in order of centroid distance. The search stops once it holds k
    /// results and, since the last partition that contributed to the top k, it has scanned at
    /// least `patience` eligible members and at least `beta` times the eligible members scanned
    /// up to that contribution. The second condition matters when the eligible neighbours are
    /// scattered rather than near the query's partitions (an ACL anti-correlated with the
    /// query, say): then the scan order says little, contributions keep arriving late, and the
    /// search keeps going. The stopping point depends only on which members each partition
    /// holds, not on their order.
    ///
    /// The caller scales `patience` and `beta` by what the calibration learned this kind of
    /// search needs (see `calibration`): on real embeddings the neighbours are spread over more
    /// partitions than in synthetic clusters, and one fixed rule either stops 40% of the
    /// searches short of a 0.95 target there or scans 1.5 times too long on the clusters. The
    /// rule itself is `calibration::stops`, which the calibration replays on trajectories.
    ///
    /// A member whose 1-bit lower bound could enter the top k is checked against its int8
    /// bound next, and only a survivor of both has its f32 vector read: three stages that read
    /// 16, 128 and 512 bytes per 1024-dimensional member.
    #[allow(clippy::too_many_arguments)]
    pub fn search(&self, q: &[f32], k: usize, patience: usize, beta: f64, sp: &ScanPlan, data: &Data, eligible: &Bitmap) -> Result<AnnResult> {
        // a plan that ended early (exact preferred) carries neither the partition order nor
        // the table; a caller scanning anyway gets them here
        let ordered;
        let order: &[(f32, u32)] = if sp.order.is_empty() {
            ordered = self.order(q);
            &ordered
        } else {
            &sp.order
        };
        let mut out = AnnResult { partitions: order.len(), ..AnnResult::default() };
        let computed;
        let (lut, rq_sum, typical): (&[f32], f32, f64) = if sp.lut.is_empty() {
            let mut rq = vec![0f32; self.dp];
            self.rot.apply(q, &mut rq);
            let rq_sum = rq.iter().sum();
            computed = build_lut(&rq);
            (&computed, rq_sum, self.typical_d2(order))
        } else {
            (&sp.lut, sp.rq_sum, sp.typical)
        };
        let inv_sqrt_dp = 1.0 / (self.dp as f32).sqrt();
        let qc = data.q8.query(q);

        let mut top = TopK { k, items: Vec::with_capacity(k + 1), id: data.id };
        let mut judged = false;
        // judged on the same neighbour as the planner's pre-check: when k is about the size of
        // the eligible part of the query's cluster, the k-th neighbour sits at its edge and is
        // as far as a typical chunk although the index found the whole cluster at once
        let k_judge = k.clamp(1, PRE_JUDGE);
        let judge = |top: &TopK| -> f64 { if top.full() { top.items[k_judge - 1].0 / typical.max(1e-12).sqrt() } else { 0.0 } };
        let (mut probed_eligible, mut stopped_at, mut last) = (0usize, order.len(), 0usize);
        for (rank, &(delta, pid)) in order.iter().enumerate() {
            let p = self.parts[pid as usize].as_ref().unwrap();
            let (inv_delta, sall) = if delta > 0.0 { (1.0 / delta, (rq_sum - p.rot_sum) / delta) } else { (0.0, 0.0) };
            let (mut scanned, mut contributed) = (0usize, false);
            let mut io: Result<()> = Ok(());
            self.visit(p, |s, codes, n, inv_ip, err, cdot| {
                if io.is_err() || !eligible.get(s as usize) {
                    return;
                }
                scanned += 1;
                let est = lb_est(lut, codes, cdot, inv_ip, inv_delta, sall, inv_sqrt_dp);
                let d2 = n * n + delta * delta - 2.0 * n * delta * est;
                let lb = if delta > 0.0 { d2 - 2.0 * n * delta * err } else { n * n };
                let worst = top.worst();
                if (lb as f64) < worst * worst {
                    out.bounded += 1;
                    // a chunk at exactly the worst distance can still enter on its id
                    match data.q8.bounds(&qc, s as usize) {
                        Ok((lb8, _)) if lb8 <= worst => {
                            out.reranked += 1;
                            match data.vectors.row(s as usize) {
                                Ok(v) => {
                                    let d = l2(q, &v) as f64;
                                    contributed |= top.offer(d, s);
                                }
                                Err(e) => io = Err(e),
                            }
                        }
                        Ok(_) => {}
                        Err(e) => io = Err(e),
                    }
                }
            })?;
            io?;
            out.members_scanned += p.len();
            out.eligible_scanned += scanned;
            out.probe_rank.insert(pid, rank);
            out.probed = rank + 1;
            if scanned == 0 {
                continue;
            }
            probed_eligible += 1;
            if contributed {
                last = out.eligible_scanned;
            }
            let stop = stops(top.full(), probed_eligible, MIN_PROBE, out.eligible_scanned, last, patience, beta);
            if !judged && top.full() && (stop || out.eligible_scanned >= FLAT_CHECK) {
                judged = true;
                out.contrast = judge(&top);
                if out.contrast > FLAT {
                    out.flat = true;
                    out.last_contribution = last;
                    return Ok(out);
                }
            }
            if stop {
                stopped_at = rank + 1;
                break;
            }
        }

        if !judged {
            out.contrast = judge(&top);
        }
        if out.eligible_scanned > 0 {
            let n = out.eligible_scanned as f64;
            update_rate(&self.bounded_rate, out.bounded as f64 / n);
            update_rate(&self.rerank_rate, out.reranked as f64 / n);
        }
        let rest = &order[stopped_at..];
        let holds_eligible = |pid: u32| -> Result<bool> {
            let p = self.parts[pid as usize].as_ref().unwrap();
            let mut any = false;
            self.visit(p, |s, _, _, _, _, _| any |= eligible.get(s as usize))?;
            Ok(any)
        };
        let mut complete = true;
        let mut certified = top.full();
        let worst = top.worst();
        for &(delta, pid) in rest {
            let far = (delta - self.parts[pid as usize].as_ref().unwrap().radius) as f64 >= worst;
            if complete || (certified && !far) {
                let holds = holds_eligible(pid)?;
                complete &= !holds;
                if !far {
                    certified &= !holds;
                }
            }
            if !complete && !certified {
                break;
            }
        }
        out.complete = complete;
        out.certified = complete || certified;
        out.last_contribution = last;
        out.geometric = if out.complete || out.certified { 1.0 } else { self.geometric_recall(order, worst, out.probed) };
        out.hits = top.items.into_iter().map(|(d, s)| (s, d)).collect();
        Ok(out)
    }

    /// The trajectory `search` would follow if it never stopped, for the background searches
    /// that calibrate its stopping rule: one `Step` per partition holding eligible members, in
    /// the same centroid order. `kth` is the exact k-th distance; a member within it (with the
    /// acceptance tests' tie tolerance) counts as found. The top k evolves as in `search`, with
    /// exact distances; a member whose int8 lower bound puts it beyond both the current k-th
    /// and `kth` can neither improve the top k nor be found, so its f32 vector is not read.
    pub fn trajectory(&self, q: &[f32], k: usize, kth: f64, data: &Data, eligible: &Bitmap) -> Result<Vec<Step>> {
        let qc = data.q8.query(q);
        let reach = kth + TIE_TOLERANCE;
        let mut top = TopK { k, items: Vec::with_capacity(k + 1), id: data.id };
        let (mut scanned_total, mut last, mut found) = (0u32, 0u32, 0u32);
        let mut steps = Vec::new();
        for (_, pid) in self.order(q) {
            let p = self.parts[pid as usize].as_ref().unwrap();
            let (mut scanned, mut contributed) = (0u32, false);
            let mut io: Result<()> = Ok(());
            self.visit(p, |s, _, _, _, _, _| {
                if io.is_err() || !eligible.get(s as usize) {
                    return;
                }
                scanned += 1;
                let lb = match data.q8.bounds(&qc, s as usize) {
                    Ok(b) => b.0,
                    Err(e) => {
                        io = Err(e);
                        return;
                    }
                };
                if lb > top.worst() && lb > reach {
                    return;
                }
                match data.vectors.row(s as usize) {
                    Ok(v) => {
                        let d = l2(q, &v) as f64;
                        found += (d <= reach) as u32;
                        contributed |= top.offer(d, s);
                    }
                    Err(e) => io = Err(e),
                }
            })?;
            io?;
            if scanned == 0 {
                continue;
            }
            scanned_total += scanned;
            if contributed {
                last = scanned_total;
            }
            steps.push((scanned_total, last, found));
        }
        Ok(steps)
    }

    /// Quake's recall estimate (Mohoney et al., OSDI 2025, §5): with ρ the k-th distance found,
    /// an unscanned partition i can only hold a closer chunk inside the ball of radius ρ around
    /// the query, on partition i's side of the hyperplane bisecting its centroid and the
    /// nearest centroid c₀. That part of the ball is a spherical cap; its share of the ball's
    /// volume is ½·I_x((d+1)/2, ½) with x = 1 − (δ_i/ρ)² and δ_i the query's distance to the
    /// hyperplane, δ_i = (D_i² − D₀²) / (2‖c_i − c₀‖). Caps are weighted by partition size,
    /// normalized over the M nearest partitions, and combined as in the paper: p₀ = Π(1 − ṽ_i),
    /// p_i = (1 − p₀)·ṽ_i, recall = Σ of p over the scanned partitions (the first `probed` in
    /// order). Only partitions whose hyperplane cuts the ball contribute, so in high
    /// dimensions the estimate is close to 1 unless a near centroid was left unscanned; the
    /// comparison with measured recall decides whether it or the scan model is kept.
    fn geometric_recall(&self, order: &[(f32, u32)], rho: f64, probed: usize) -> f64 {
        if order.is_empty() || probed == 0 || !(rho > 0.0) {
            return 1.0;
        }
        let m = ((order.len() as f64 * GEOM_FRACTION).ceil() as usize).max(probed + GEOM_EXTRA).min(order.len());
        let (d0, pid0) = order[0];
        let c0 = &self.parts[pid0 as usize].as_ref().unwrap().centroid;
        let a = (self.dim as f64 + 1.0) / 2.0;
        let mut v = vec![0f64; m];
        for (i, &(di, pid)) in order.iter().enumerate().take(m).skip(1) {
            let p = self.parts[pid as usize].as_ref().unwrap();
            let cc = l2(c0, &p.centroid) as f64;
            if cc <= 0.0 {
                continue;
            }
            let delta = ((di as f64).powi(2) - (d0 as f64).powi(2)) / (2.0 * cc);
            if delta >= rho {
                continue;
            }
            let x = 1.0 - (delta / rho).powi(2);
            v[i] = 0.5 * betai(a, 0.5, x) * p.len() as f64;
        }
        let total: f64 = v.iter().sum();
        if total <= 0.0 {
            return 1.0;
        }
        let p0 = v.iter().skip(1).map(|x| 1.0 - x / total).product::<f64>();
        let scanned: f64 = v.iter().take(probed.min(m)).skip(1).map(|x| (1.0 - p0) * x / total).sum();
        (p0 + scanned).clamp(0.0, 1.0)
    }

    /// Every invariant the index must keep; used by tests and `check`.
    pub fn check(&self, alive: &Bitmap) -> std::result::Result<(), String> {
        let mut seen = vec![false; self.slot_part.len()];
        for (pid, p) in self.parts.iter().enumerate() {
            let Some(p) = p else { continue };
            let w = self.words;
            let body = self.body(p).map_err(|e| e.to_string())?;
            if let Some(b) = &body {
                let n = b.len();
                if n != p.blob_rows as usize || b.codes.len() != n * w || b.norm.len() != n || b.inv_ip.len() != n || b.err.len() != n || b.cdot.len() != n {
                    return Err(format!("partition {pid}: column lengths differ"));
                }
            }
            let d = &p.delta;
            if d.codes.len() != d.len() * w || d.norm.len() != d.len() || d.inv_ip.len() != d.len() || d.err.len() != d.len() || d.cdot.len() != d.len() {
                return Err(format!("partition {pid}: delta column lengths differ"));
            }
            let mut norm2 = 0f64;
            let mut rows: Vec<(usize, u32, f32)> = Vec::new();
            if let Some(b) = &body {
                for i in 0..b.len() {
                    if !p.dead.get(i) {
                        rows.push((i, b.members[i], b.norm[i]));
                    }
                }
            }
            for i in 0..d.len() {
                rows.push((p.blob_rows as usize + i, d.members[i], d.norm[i]));
            }
            if rows.len() != p.len() {
                return Err(format!("partition {pid}: {} rows but length {}", rows.len(), p.len()));
            }
            for (pos, s, norm) in rows {
                norm2 += (norm * norm) as f64;
                let si = s as usize;
                if si >= seen.len() || seen[si] {
                    return Err(format!("slot {s} is a member twice or out of range"));
                }
                seen[si] = true;
                if self.slot_part[si] != pid as u32 || self.slot_pos[si] != pos as u32 {
                    return Err(format!("slot {s}: position map is stale"));
                }
                if si >= alive.len() || !alive.get(si) {
                    return Err(format!("slot {s} is indexed but not live"));
                }
                if norm > p.radius {
                    return Err(format!("partition {pid}: radius below a member norm"));
                }
                if (self.slot_norm[si] - norm).abs() > 1e-6 * norm.max(1.0) {
                    return Err(format!("slot {s}: norm map is stale"));
                }
            }
            if (norm2 - p.norm2).abs() > 1e-9 * norm2.max(1.0) {
                return Err(format!("partition {pid}: norm² sum {} but members sum to {norm2}", p.norm2));
            }
        }
        for s in alive.ones() {
            if !seen.get(s as usize).copied().unwrap_or(false) {
                return Err(format!("live slot {s} is not indexed"));
            }
        }
        Ok(())
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// ln Γ(x) by the Lanczos approximation (g = 7, 9 terms), accurate to about 1e-15.
fn ln_gamma(x: f64) -> f64 {
    use std::f64::consts::PI;
    const G: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        return (PI / (PI * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut acc = G[0];
    for (i, g) in G.iter().enumerate().skip(1) {
        acc += g / (x + i as f64);
    }
    let t = x + 7.5;
    0.5 * (2.0 * PI).ln() + (x + 0.5) * t.ln() - t + acc.ln()
}

/// The continued fraction of the incomplete beta function (modified Lentz).
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    const FPMIN: f64 = 1e-300;
    let (qab, qap, qam) = (a + b, a + 1.0, a - 1.0);
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FPMIN {
        d = FPMIN;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=2000 {
        let m = m as f64;
        let m2 = 2.0 * m;
        for aa in [m * (b - m) * x / ((qam + m2) * (a + m2)), -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))] {
            d = 1.0 + aa * d;
            if d.abs() < FPMIN {
                d = FPMIN;
            }
            c = 1.0 + aa / c;
            if c.abs() < FPMIN {
                c = FPMIN;
            }
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < 1e-14 {
                return h;
            }
        }
    }
    h
}

/// The regularized incomplete beta function I_x(a, b).
pub fn betai(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bt = (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

fn mean<'a>(vs: impl Iterator<Item = &'a [f32]>, dim: usize) -> Option<Vec<f32>> {
    let mut acc = vec![0f64; dim];
    let mut n = 0usize;
    for v in vs {
        for (a, x) in acc.iter_mut().zip(v) {
            *a += *x as f64;
        }
        n += 1;
    }
    (n > 0).then(|| acc.into_iter().map(|a| (a / n as f64) as f32).collect())
}

/// The estimate of ⟨o, q⟩ for a member, from its code.
#[inline]
fn lb_est(lut: &[f32], codes: &[u64], cdot: f32, inv_ip: f32, inv_delta: f32, sall: f32, inv_sqrt_dp: f32) -> f32 {
    if inv_delta == 0.0 {
        return 0.0;
    }
    let s1 = (code_sum(lut, codes) - cdot) * inv_delta;
    (2.0 * s1 - sall) * inv_sqrt_dp * inv_ip
}

/// lut[j·256 + b] = Σ of rq over the bits set in byte value b of code byte j.
fn build_lut(rq: &[f32]) -> Vec<f32> {
    let nbytes = rq.len() / 8;
    let mut lut = vec![0f32; nbytes * 256];
    for j in 0..nbytes {
        let t = &mut lut[j * 256..(j + 1) * 256];
        for b in 1..256usize {
            t[b] = t[b & (b - 1)] + rq[8 * j + b.trailing_zeros() as usize];
        }
    }
    lut
}

#[inline]
fn code_sum(lut: &[f32], code: &[u64]) -> f32 {
    let mut acc = [0f32; 4];
    for (w, &x) in code.iter().enumerate() {
        let base = w * 8 * 256;
        for byte in 0..8 {
            acc[byte & 3] += lut[base + byte * 256 + ((x >> (8 * byte)) & 0xff) as usize];
        }
    }
    (acc[0] + acc[1]) + (acc[2] + acc[3])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paged::PagedArray;
    use crate::store::io::SimIo;

    fn store() -> Arc<Store> {
        Arc::new(Store::create(Arc::new(SimIo::new()), 256).unwrap())
    }

    fn unit(v: Vec<f32>) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / n).collect()
    }

    fn random_vectors(n: usize, dim: usize, seed: u64) -> Vec<f32> {
        let mut s = seed;
        let mut out = Vec::with_capacity(n * dim);
        for _ in 0..n {
            // sum of uniforms is close enough to Gaussian for a direction
            let v: Vec<f32> = (0..dim).map(|_| (0..4).map(|_| (splitmix(&mut s) >> 40) as f32 / (1u64 << 24) as f32 - 0.5).sum()).collect();
            out.extend(unit(v));
        }
        out
    }

    fn id(s: u32) -> String {
        format!("c{s:05}")
    }

    /// The vectors as a paged array and an int8 copy on the same store.
    fn data(st: &Arc<Store>, vs: &[f32], dim: usize, keep: bool) -> (PagedArray<f32>, Quantized) {
        let mut vectors = PagedArray::new(st.clone(), dim, keep);
        let mut q8 = Quantized::new(dim, st.clone(), keep);
        for (i, v) in vs.chunks_exact(dim).enumerate() {
            vectors.push(v).unwrap();
            q8.push_slot().unwrap();
            q8.set(i, v).unwrap();
        }
        (vectors, q8)
    }

    fn checkpoint(st: &Arc<Store>, ivf: &mut Ivf, vectors: &mut PagedArray<f32>, q8: &mut Quantized, csn: u64) {
        let mut cp = st.checkpoint();
        vectors.flush(&mut cp).unwrap();
        q8.flush(&mut cp).unwrap();
        ivf.flush(&mut cp).unwrap();
        let rel = cp.finish(b"s", csn).unwrap();
        st.release(rel);
    }

    #[test]
    fn incomplete_beta_matches_known_values_and_the_3d_cap() {
        assert!((betai(2.0, 3.0, 0.4) - 0.5248).abs() < 1e-4);
        assert!((betai(0.5, 0.5, 0.5) - 0.5).abs() < 1e-12);
        for &(a, b, x) in &[(512.5, 0.5, 0.99), (512.5, 0.5, 0.5), (2.0, 0.5, 0.75), (30.0, 0.5, 0.999)] {
            let s = betai(a, b, x) + betai(b, a, 1.0 - x);
            assert!((s - 1.0).abs() < 1e-10, "I_x({a},{b}) symmetry: {s}");
        }
        // in three dimensions the cap at height r − δ has volume share (r − δ)²(2r + δ) / 4r³
        for &ratio in &[0.1f64, 0.5, 0.9] {
            let cap = 0.5 * betai(2.0, 0.5, 1.0 - ratio * ratio);
            let exact = (1.0 - ratio).powi(2) * (2.0 + ratio) / 4.0;
            assert!((cap - exact).abs() < 1e-9, "δ/ρ = {ratio}: {cap} vs {exact}");
        }
        // high dimensions: the cap is negligible unless the hyperplane nearly bisects the ball
        assert!(0.5 * betai(512.5, 0.5, 1.0 - 0.3f64.powi(2)) < 1e-15);
        assert!(0.5 * betai(512.5, 0.5, 1.0 - 0.01f64.powi(2)) > 0.3);
    }

    #[test]
    fn rotation_is_orthogonal() {
        let r = Rotation::new(100, 7);
        let v = random_vectors(2, 100, 1);
        let (mut a, mut b) = (vec![0f32; r.dp], vec![0f32; r.dp]);
        r.apply(&v[..100], &mut a);
        r.apply(&v[100..], &mut b);
        assert!((dot(&a, &a) - 1.0).abs() < 1e-4);
        assert!((dot(&a, &b) - dot(&v[..100], &v[100..])).abs() < 1e-4);
    }

    #[test]
    fn lower_bounds_hold_and_estimates_are_close() {
        let (dim, n) = (256, 2000);
        let st = store();
        let vs = random_vectors(n, dim, 3);
        let (vectors, _) = data(&st, &vs, dim, true);
        let mut ivf = Ivf::new(dim, 11, st.clone(), true);
        for s in 0..n as u32 {
            ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
        }
        ivf.maintain(&vectors, &id, 100).unwrap();
        let alive = Bitmap::from_fn(n, |_| true);
        ivf.check(&alive).unwrap();
        assert!(ivf.partitions() >= 2);

        let q = &random_vectors(1, dim, 99)[..];
        let mut rq = vec![0f32; ivf.dp];
        ivf.rot.apply(q, &mut rq);
        let rq_sum: f32 = rq.iter().sum();
        let lut = build_lut(&rq);
        // the error should be unbiased and about one bound unit (err / EPS0) in size
        let (mut violations, mut total, mut signed, mut abs, mut unit) = (0, 0, 0f64, 0f64, 0f64);
        for p in ivf.parts.iter().flatten() {
            let delta = l2(q, &p.centroid);
            let sall = (rq_sum - p.rot_sum) / delta;
            ivf.visit(p, |s, codes, n, inv_ip, err, cdot| {
                let s1 = (code_sum(&lut, codes) - cdot) / delta;
                let est = (2.0 * s1 - sall) / (ivf.dp as f32).sqrt() * inv_ip;
                let d = l2(q, &vs[s as usize * dim..(s as usize + 1) * dim]);
                let lb = n * n + delta * delta - 2.0 * n * delta * (est + err);
                let e = (n * n + delta * delta - 2.0 * n * delta * est - d * d) as f64;
                total += 1;
                violations += (lb > d * d + 1e-4) as usize;
                signed += e;
                abs += e.abs();
                unit += (2.0 * n * delta * err / EPS0) as f64;
            })
            .unwrap();
        }
        let t = total as f64;
        assert!(violations * 1000 <= total, "{violations} of {total} lower bounds exceeded the true distance");
        assert!((signed / t).abs() < 0.2 * unit / t, "biased: mean error {} vs unit {}", signed / t, unit / t);
        assert!(abs / t < 1.2 * unit / t, "mean |error| {} is above the bound unit {}", abs / t, unit / t);
    }

    #[test]
    fn search_finds_the_exact_top_k_when_probing_everything() {
        let (dim, n, k) = (64, 3000, 10);
        let vs = random_vectors(n, dim, 5);
        for keep in [true, false] {
            let st = store();
            let (mut vectors, mut q8) = data(&st, &vs, dim, keep);
            let mut ivf = Ivf::new(dim, 2, st.clone(), keep);
            for s in 0..n as u32 {
                ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
                if s % 500 == 499 {
                    ivf.maintain(&vectors, &id, 100).unwrap();
                }
                if s == 1999 {
                    // half the data goes through a checkpoint, the rest stays in the deltas
                    checkpoint(&st, &mut ivf, &mut vectors, &mut q8, 1);
                }
            }
            ivf.maintain(&vectors, &id, 100).unwrap();
            let eligible = Bitmap::from_fn(n, |i| i % 3 != 0);
            ivf.check(&Bitmap::from_fn(n, |_| true)).unwrap();
            let q = &random_vectors(1, dim, 77)[..];
            let data = Data { vectors: &vectors, q8: &q8, id: &id };
            let sp = ivf.plan(q, k, usize::MAX, 2.0 / 3.0, &eligible, eligible.count(), 1, 0.05).unwrap();
            assert!(!sp.prefers_ann(), "a patience of usize::MAX means a full scan, which the cost model must price above the exact one");
            let got = ivf.search(q, k, usize::MAX, 0.0, &sp, &data, &eligible).unwrap();
            assert!(got.reranked < got.bounded, "the int8 bound pruned nothing: {} of {}", got.reranked, got.bounded);
            let mut exact: Vec<(f64, u32)> =
                eligible.ones().map(|s| (l2(q, &vs[s as usize * dim..(s as usize + 1) * dim]) as f64, s)).collect();
            exact.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            assert!(got.complete);
            assert_eq!(got.hits.iter().map(|h| h.0).collect::<Vec<_>>(), exact[..k].iter().map(|e| e.1).collect::<Vec<_>>());
            // the same after a second checkpoint and a restore from its meta
            checkpoint(&st, &mut ivf, &mut vectors, &mut q8, 2);
            let meta = ivf.meta();
            let ivf2 = Ivf::restore(dim, 2, st.clone(), keep, meta);
            ivf2.check(&Bitmap::from_fn(n, |_| true)).unwrap();
            let data = Data { vectors: &vectors, q8: &q8, id: &id };
            let got2 = ivf2.search(q, k, usize::MAX, 0.0, &sp, &data, &eligible).unwrap();
            assert_eq!(got2.hits, got.hits);
            if !keep {
                assert!(ivf2.resident_bytes() < n * 16, "paged mode keeps no rows: {}", ivf2.resident_bytes());
            }
        }
    }

    #[test]
    fn the_trajectory_replays_the_search_at_any_patience() {
        // clustered, so that the scan order is informative and the search does not give up
        let (dim, n, k) = (64, 4000, 10);
        let centers = random_vectors(40, dim, 21);
        let noise = random_vectors(n, dim, 22);
        let mut vs = Vec::with_capacity(n * dim);
        for i in 0..n {
            let c = &centers[(i % 40) * dim..(i % 40 + 1) * dim];
            vs.extend(unit(c.iter().zip(&noise[i * dim..(i + 1) * dim]).map(|(a, b)| a + 0.5 * b).collect()));
        }
        let st = store();
        let (vectors, q8) = data(&st, &vs, dim, true);
        let mut ivf = Ivf::new(dim, 3, st.clone(), true);
        for s in 0..n as u32 {
            ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
            if s % 500 == 499 {
                ivf.maintain(&vectors, &id, 100).unwrap();
            }
        }
        ivf.maintain(&vectors, &id, 100).unwrap();
        assert!(ivf.partitions() >= 4);
        let eligible = Bitmap::from_fn(n, |i| i % 4 != 0);
        let data = Data { vectors: &vectors, q8: &q8, id: &id };
        let mut checked = 0;
        for qi in 0..6 {
            let q = &vs[(17 + 331 * qi) * dim..(18 + 331 * qi) * dim];
            let mut exact: Vec<f64> = eligible.ones().map(|s| l2(q, &vs[s as usize * dim..(s as usize + 1) * dim]) as f64).collect();
            exact.sort_by(|a, b| a.total_cmp(b));
            let kth = exact[k - 1];
            let steps = ivf.trajectory(q, k, kth, &data, &eligible).unwrap();
            let end = *steps.last().unwrap();
            assert_eq!(end.0 as usize, eligible.count(), "the trajectory covers every eligible member");
            assert!(end.2 as usize >= k, "and finds the whole top k");
            assert!(steps.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1 && w[0].2 <= w[1].2));
            for patience in [1usize, 40, 150, 600] {
                for beta in [0.0, 0.5, 2.0] {
                    let sp = ivf.plan(q, k, patience, 0.75, &eligible, eligible.count(), 1, 0.05).unwrap();
                    let got = ivf.search(q, k, patience, beta, &sp, &data, &eligible).unwrap();
                    if got.flat {
                        continue;
                    }
                    let at = steps
                        .iter()
                        .enumerate()
                        .find(|&(j, &(e, l, _))| stops(e as usize >= k, j + 1, MIN_PROBE, e as usize, l as usize, patience, beta))
                        .map_or(steps.len() - 1, |(j, _)| j);
                    let found = got.hits.iter().filter(|h| h.1 <= kth + TIE_TOLERANCE).count();
                    let ctx = format!("query {qi}, patience {patience}, β {beta}");
                    assert_eq!(steps[at].0 as usize, got.eligible_scanned, "{ctx}");
                    assert_eq!(steps[at].1 as usize, got.last_contribution, "{ctx}");
                    assert_eq!((steps[at].2 as usize).min(k), found, "{ctx}");
                    checked += 1;
                }
            }
        }
        assert!(checked >= 36, "only {checked} searches were not judged flat");
    }

    #[test]
    fn removals_merges_and_checkpoints_keep_the_index_consistent() {
        let (dim, n) = (32, 4000);
        let vs = random_vectors(n, dim, 9);
        for keep in [true, false] {
            let st = store();
            let (mut vectors, mut q8) = data(&st, &vs, dim, keep);
            let mut ivf = Ivf::new(dim, 4, st.clone(), keep);
            for s in 0..n as u32 {
                ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
            }
            ivf.maintain(&vectors, &id, 1000).unwrap();
            checkpoint(&st, &mut ivf, &mut vectors, &mut q8, 1);
            let before = ivf.partitions();
            let mut alive = Bitmap::from_fn(n, |_| true);
            for s in (0..n as u32).filter(|s| s % 10 != 0) {
                ivf.remove(s);
                alive.clear(s as usize);
            }
            ivf.check(&alive).unwrap();
            ivf.maintain(&vectors, &id, 1000).unwrap();
            ivf.check(&alive).unwrap();
            assert!(ivf.partitions() < before);
            assert!(ivf.stats.merges > 0 && ivf.stats.splits > 0);
            checkpoint(&st, &mut ivf, &mut vectors, &mut q8, 2);
            ivf.check(&alive).unwrap();
            let used = st.stats().used_pages;
            // re-adding the removed slots fills deltas again; another checkpoint folds them in
            for s in (0..n as u32).filter(|s| s % 10 != 0) {
                ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
                alive.set(s as usize);
            }
            ivf.maintain(&vectors, &id, 1000).unwrap();
            ivf.check(&alive).unwrap();
            checkpoint(&st, &mut ivf, &mut vectors, &mut q8, 3);
            ivf.check(&alive).unwrap();
            assert!(st.stats().used_pages > used);
            let restored = Ivf::restore(dim, 4, st.clone(), keep, ivf.meta());
            restored.check(&alive).unwrap();
        }
    }

    #[test]
    fn the_two_level_index_assigns_like_brute_force() {
        let (dim, n) = (16, 300_000);
        let vs = random_vectors(n, dim, 31);
        let st = store();
        let (vectors, _) = data(&st, &vs, dim, true);
        let mut ivf = Ivf::new(dim, 5, st.clone(), true);
        for s in 0..n as u32 {
            ivf.insert(s, NONE, &vs[s as usize * dim..(s as usize + 1) * dim]);
            if s % 2000 == 1999 {
                ivf.maintain(&vectors, &id, 1000).unwrap();
            }
        }
        ivf.maintain(&vectors, &id, 1000).unwrap();
        assert!(ivf.partitions() >= COARSE_MIN, "{} partitions", ivf.partitions());
        assert!(ivf.coarse.is_some());
        let qs = random_vectors(500, dim, 32);
        let mut agree = 0;
        for q in qs.chunks_exact(dim) {
            let fast = ivf.nearest(q).unwrap();
            let mut best: Option<(f32, u32)> = None;
            for (pid, p) in ivf.parts.iter().enumerate() {
                if let Some(p) = p {
                    let d = l2(q, &p.centroid);
                    if best.is_none_or(|b| d < b.0) {
                        best = Some((d, pid as u32));
                    }
                }
            }
            agree += (fast == best.unwrap().1) as usize;
        }
        assert_eq!(agree, 500, "assignments must match brute force exactly");
    }
}

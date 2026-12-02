//! How far an approximate search scans, and the recall it reports, both learned from
//! measurement.
//!
//! The scan stops once it has gone `patience` eligible chunks past its last improvement of the
//! top k, and β times as far as that improvement happened (see `ann::Ivf::search`). How long
//! that has to be depends on the data: in synthetic clusters a quarter of the default patience
//! reaches a 0.95 target, while on real embeddings (Cohere wiki vectors) the default stopped
//! 40% of the searches short of it, because the neighbours are spread over more partitions.
//! No fixed rule fits both, and a per-search model of the recall cannot tell them apart: the
//! E2 model 1 − (1 − m/N)·ρ^k (ρ the share of the scan before the last improvement) is near 1
//! whenever the scan has gone well past its last improvement, which it has in both cases.
//!
//! So the rule's patience and β are multiplied by a scale learned per kind of search (target,
//! k class, selectivity half-decade, and contrast: how much closer the nearest eligible chunks
//! are than a typical one). A sample of approximate searches is re-run in the background: the
//! exact answer, and the trajectory the scan would have followed if it never stopped (after
//! each partition: eligible chunks scanned, where the last improvement was, how many of the
//! exact top k were found). Replaying the stopping rule on a trajectory gives the recall the
//! search would have had at every scale in `SCALES` at once. A kind's scale is the smallest one
//! whose mean recall is at least the target with a one-sided 95% margin; its reported recall
//! is the mean measured at that scale. A kind with too few measurements borrows those of its
//! selectivity class (any contrast), and with none uses `DEFAULT_SCALE`, which is what the real
//! embeddings needed, and reports the E2 model, saying that it is not yet measured.
//!
//! This is the auto-tuning of `nprobe` on sample queries that every IVF user does by hand,
//! done online, per filter selectivity and per kind of query, and kept with the file.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// The multipliers of patience and β that the calibration chooses from.
pub const SCALES: [f64; 15] = [0.125, 0.18, 0.25, 0.35, 0.5, 0.7, 1.0, 1.4, 2.0, 2.8, 4.0, 5.6, 8.0, 11.0, 16.0];
const N_SCALES: usize = SCALES.len();
/// The scale before a kind of search has been measured: a 0.95 target on the Cohere wiki
/// vectors (100k × 1024) needed about 2; synthetic clusters needed 0.25.
pub const DEFAULT_SCALE: f64 = 2.0;
/// Measurements a kind (or its selectivity class) needs before its own scale is used.
const MIN_SAMPLES: u64 = 8;
/// One-sided 95% normal quantile for the margin on the mean recall.
const Z: f64 = 1.645;
/// Pseudo-measurements, at the target less PRIOR_SHORTFALL, mixed into every decision: a kind
/// whose few measurements all came out perfect still needs some of them before the scale
/// drops far.
const PRIOR_WEIGHT: f64 = 2.0;
const PRIOR_SHORTFALL: f64 = 0.05;
/// Every search of a new kind is measured until this many have been sampled, then one in EVERY.
const BOOTSTRAP: u64 = 8;
const EVERY: u64 = 16;
/// A returned chunk counts as a hit if its distance is within this of the exact k-th: the
/// acceptance tests' tie tolerance.
pub const TIE_TOLERANCE: f64 = 1e-6;
/// `Bucket::contrast` of a selectivity class: every contrast pooled.
const ANY_CONTRAST: u8 = u8::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Bucket {
    target_bp: u16,
    k: u8,
    half_decade: i8,
    contrast: u8,
}

impl Bucket {
    pub fn of(target: f64, k: usize, eligible: usize, live: usize, contrast: f64) -> Self {
        let sel = eligible as f64 / live.max(1) as f64;
        Bucket {
            target_bp: (target * 10_000.0).round() as u16,
            k: if k <= 10 { 0 } else if k <= 100 { 1 } else { 2 },
            half_decade: (2.0 * sel.log10()).floor().clamp(-12.0, 0.0) as i8,
            contrast: (contrast * 10.0).floor().clamp(0.0, 9.0) as u8,
        }
    }

    /// The selectivity class: the same target, k class and selectivity, any contrast.
    pub fn class(self) -> Self {
        Bucket { contrast: ANY_CONTRAST, ..self }
    }
}

/// The E2 per-search model, reported while a kind of search is not yet measured: if the scan
/// order carried no information about distance, the last improvement before scanning m of N
/// eligible chunks would fall at about m·U^(1/k), so ρ^k (ρ the share of the scan before the
/// last improvement) is how likely the observed ρ is under an uninformative order.
pub fn model(k: usize, eligible: usize, eligible_scanned: usize, last_contribution: usize) -> f64 {
    if eligible_scanned == 0 || eligible == 0 {
        return 1.0;
    }
    let unscanned = 1.0 - (eligible_scanned as f64 / eligible as f64).min(1.0);
    let rho = last_contribution as f64 / eligible_scanned as f64;
    1.0 - unscanned * rho.powi(k.min(i32::MAX as usize) as i32)
}

/// The patience and β of the stopping rule at `scale`.
pub fn scaled(patience: usize, beta: f64, scale: f64) -> (usize, f64) {
    (((patience as f64) * scale).ceil().max(1.0) as usize, beta * scale)
}

/// The stopping rule of `ann::Ivf::search` after a partition: the top k is full, at least
/// `min_probe` partitions held eligible chunks, and the scan has gone `patience` and β times
/// its last improvement's position past that improvement.
pub fn stops(top_full: bool, probed_eligible: usize, min_probe: usize, scanned: usize, last: usize, patience: usize, beta: f64) -> bool {
    top_full && probed_eligible >= min_probe && scanned - last >= patience.max((beta * last as f64) as usize)
}

/// One step of a scan trajectory, after a partition that held eligible chunks: (eligible
/// chunks scanned, eligible chunks scanned up to the last improvement of the top k, chunks of
/// the exact top k found).
pub type Step = (u32, u32, u32);

/// What replaying the stopping rule on one trajectory gives at every scale in `SCALES`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    pub recall: [f64; N_SCALES],
    /// Share of the eligible chunks scanned before stopping: what the cost model needs.
    pub scanned: [f64; N_SCALES],
}

/// Replay the stopping rule on `steps` (a trajectory over every eligible chunk) at every scale.
pub fn curve(steps: &[Step], k: usize, expected: usize, min_probe: usize, patience: usize, beta: f64) -> Curve {
    let mut out = Curve { recall: [1.0; N_SCALES], scanned: [1.0; N_SCALES] };
    let Some(&(total, ..)) = steps.last() else { return out };
    if expected == 0 || total == 0 {
        return out;
    }
    let recall = |found: u32| (found as usize).min(expected) as f64 / expected as f64;
    for (i, &scale) in SCALES.iter().enumerate() {
        let (p, b) = scaled(patience, beta, scale);
        let at = steps
            .iter()
            .enumerate()
            .find(|&(j, &(e, l, _))| stops(e as usize >= k, j + 1, min_probe, e as usize, l as usize, p, b))
            .map_or(steps.len() - 1, |(j, _)| j);
        out.recall[i] = recall(steps[at].2);
        out.scanned[i] = steps[at].0 as f64 / total as f64;
    }
    out
}

#[derive(Default)]
struct Stats {
    issued: u64,
    sampled: u64,
    n: u64,
    /// Σ recall, Σ recall² and Σ share of the eligible chunks scanned, at each scale.
    sum: [f64; N_SCALES],
    sumsq: [f64; N_SCALES],
    scan: [f64; N_SCALES],
}

/// The scale a search uses and the recall it reports.
#[derive(Clone, Copy, Debug)]
pub struct Choice {
    pub scale: f64,
    /// Mean measured recall at `scale`; None before measurements.
    pub estimate: Option<f64>,
    /// Mean share of the eligible chunks a search of this kind scans at `scale`.
    pub scanned: Option<f64>,
    /// Measurements behind it (of the kind or of its selectivity class).
    pub samples: u64,
    /// The kind had too few measurements and its selectivity class decided.
    pub pooled: bool,
}

impl Stats {
    fn add(&mut self, c: &Curve) {
        self.n += 1;
        for i in 0..N_SCALES {
            self.sum[i] += c.recall[i];
            self.sumsq[i] += c.recall[i] * c.recall[i];
            self.scan[i] += c.scanned[i];
        }
    }

    /// (scale, mean recall, mean share scanned) of the smallest scale that reaches `target`.
    fn choose(&self, target: f64) -> (f64, f64, f64) {
        let n = self.n as f64;
        let w = PRIOR_WEIGHT;
        let prior = (target - PRIOR_SHORTFALL).max(0.0);
        for (i, &scale) in SCALES.iter().enumerate() {
            let m = (self.sum[i] + w * prior) / (n + w);
            let m2 = (self.sumsq[i] + w * prior * prior) / (n + w);
            let var = (m2 - m * m).max(0.0) * (n + w) / (n + w - 1.0);
            if m - Z * (var / (n + w)).sqrt() >= target {
                return (scale, self.sum[i] / n, self.scan[i] / n);
            }
        }
        let last = N_SCALES - 1;
        (SCALES[last], self.sum[last] / n, self.scan[last] / n)
    }
}

/// One bucket's measurements as persisted with the file.
#[derive(Serialize, Deserialize)]
pub struct SavedBucket {
    bucket: Bucket,
    n: u64,
    sum: [f64; N_SCALES],
    sumsq: [f64; N_SCALES],
    scan: [f64; N_SCALES],
}

pub type Saved = Vec<SavedBucket>;

#[derive(Default)]
pub struct Calibration {
    buckets: HashMap<Bucket, Stats>,
    pub samples: u64,
    /// Shadow searches skipped because a commit changed the data first.
    pub dropped: u64,
    /// Measurements recorded since the last `export`.
    pub unsaved: u64,
}

impl Calibration {
    /// Everything measured so far, to persist with the file; clears `unsaved`.
    pub fn export(&mut self) -> Saved {
        self.unsaved = 0;
        let mut rows: Saved = self
            .buckets
            .iter()
            .filter(|(_, s)| s.n > 0)
            .map(|(b, s)| SavedBucket { bucket: *b, n: s.n, sum: s.sum, sumsq: s.sumsq, scan: s.scan })
            .collect();
        rows.sort_by_key(|r| (r.bucket.target_bp, r.bucket.k, r.bucket.half_decade, r.bucket.contrast));
        rows
    }

    /// Measurements persisted by an earlier session; a kind with enough of them skips the
    /// bootstrap sampling.
    pub fn import(&mut self, rows: Saved) {
        for r in rows {
            let s = self.buckets.entry(r.bucket).or_default();
            s.n += r.n;
            for i in 0..N_SCALES {
                s.sum[i] += r.sum[i];
                s.sumsq[i] += r.sumsq[i];
                s.scan[i] += r.scan[i];
            }
            s.sampled = s.sampled.max(r.n);
            // every measurement is in exactly one class
            if r.bucket.contrast == ANY_CONTRAST {
                self.samples += r.n;
            }
        }
    }

    /// Count a search of kind `b`; true if it should be re-run in the background.
    pub fn should_sample(&mut self, b: Bucket) -> bool {
        let s = self.buckets.entry(b).or_default();
        s.issued += 1;
        let take = s.sampled < BOOTSTRAP || s.issued.is_multiple_of(EVERY);
        s.sampled += take as u64;
        take
    }

    /// Record a measured recall curve (see `curve`) for kind `b` and its selectivity class; a
    /// `b` that is itself a class (the planner judged no contrast) is recorded once.
    pub fn record(&mut self, b: Bucket, c: &Curve) {
        if b != b.class() {
            self.buckets.entry(b).or_default().add(c);
        }
        self.buckets.entry(b.class()).or_default().add(c);
        self.samples += 1;
        self.unsaved += 1;
    }

    /// The scale for a search of kind `b` and the recall to report for it.
    pub fn choose(&self, b: Bucket, target: f64) -> Choice {
        for (key, pooled) in [(b, b == b.class()), (b.class(), true)] {
            if let Some(s) = self.buckets.get(&key).filter(|s| s.n >= MIN_SAMPLES) {
                let (scale, estimate, scanned) = s.choose(target);
                return Choice { scale, estimate: Some(estimate), scanned: Some(scanned), samples: s.n, pooled };
            }
        }
        Choice { scale: DEFAULT_SCALE, estimate: None, scanned: None, samples: 0, pooled: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN_PROBE: usize = 2;

    /// A scan of 10 partitions of 100 eligible chunks with k = 10: improvements in the first
    /// three partitions find 8 of the top 10, the 9th turns up in partition 6 and the 10th in
    /// partition 10.
    fn steps() -> Vec<Step> {
        let found = [5, 7, 8, 8, 8, 9, 9, 9, 9, 10];
        let last = [100, 200, 300, 300, 300, 600, 600, 600, 600, 1000];
        (0..10).map(|j| (100 * (j as u32 + 1), last[j], found[j])).collect()
    }

    fn at(c: &Curve, s: f64) -> f64 {
        c.recall[SCALES.iter().position(|&x| x == s).unwrap()]
    }

    fn of(recall: [f64; N_SCALES]) -> Curve {
        Curve { recall, scanned: std::array::from_fn(|i| (SCALES[i] / 16.0).min(1.0)) }
    }

    #[test]
    fn replaying_the_rule_gives_recall_rising_with_the_scale() {
        // patience 200, β 0: stops 200 past the last improvement
        let c = curve(&steps(), 10, 10, MIN_PROBE, 200, 0.0);
        for w in c.recall.windows(2).chain(c.scanned.windows(2)) {
            assert!(w[0] <= w[1], "{c:?}");
        }
        assert_eq!(c.scanned[SCALES.iter().position(|&x| x == 1.0).unwrap()], 0.5, "stopped after 500 of 1000");
        assert_eq!(at(&c, 1.0), 0.8, "stops after partition 5, 200 past the improvement at 300");
        assert_eq!(at(&c, 1.4), 0.9, "280 past: not before partition 6, then after partition 9");
        assert_eq!(at(&c, 2.0), 1.0, "400 past is never reached, so the scan runs to the end");
        // β: also go β·last past the last improvement
        let c = curve(&steps(), 10, 10, MIN_PROBE, 1, 0.5);
        assert_eq!(at(&c, 1.0), 0.8, "200 past 300 is at least 0.5 × 300");
        assert_eq!(at(&c, 2.0), 1.0, "1.0 × 300, then 1.0 × 600, are never reached");
    }

    #[test]
    fn the_rule_needs_a_full_top_k_and_two_partitions() {
        // k larger than everything scanned until the 3rd partition
        let c = curve(&steps(), 250, 10, MIN_PROBE, 1, 0.0);
        assert!(c.recall.iter().all(|&r| r >= 0.8));
        assert!(!stops(true, 1, MIN_PROBE, 1000, 0, 1, 0.0), "one partition is never enough");
        assert!(!stops(false, 5, MIN_PROBE, 1000, 0, 1, 0.0), "nor a top k that is not full");
    }

    fn calibrated(curves: &[[f64; N_SCALES]]) -> Calibration {
        let mut c = Calibration::default();
        let b = Bucket::of(0.95, 10, 500, 1000, 0.5);
        for x in curves {
            c.record(b, &of(*x));
        }
        c
    }

    #[test]
    fn the_smallest_scale_that_reaches_the_target_is_chosen() {
        let b = Bucket::of(0.95, 10, 500, 1000, 0.5);
        assert_eq!(Calibration::default().choose(b, 0.95).scale, DEFAULT_SCALE);
        assert!(Calibration::default().choose(b, 0.95).estimate.is_none());

        // recall 0.9 up to scale 1, 1.0 from 1.4 on
        let x: [f64; N_SCALES] = std::array::from_fn(|i| if SCALES[i] < 1.4 { 0.9 } else { 1.0 });
        let few = calibrated(&vec![x; MIN_SAMPLES as usize - 1]);
        assert_eq!(few.choose(b, 0.95).scale, DEFAULT_SCALE, "too few measurements");
        let c = calibrated(&vec![x; 40]);
        let got = c.choose(b, 0.95);
        assert_eq!((got.scale, got.estimate, got.samples, got.pooled), (1.4, Some(1.0), 40, false));
        assert!(got.scanned.is_some_and(|f| (f - 1.4 / 16.0).abs() < 1e-12), "{got:?}");

        // a kind without measurements borrows its selectivity class
        let other = Bucket::of(0.95, 10, 500, 1000, 0.8);
        let got = c.choose(other, 0.95);
        assert!(got.pooled && got.scale == 1.4, "{got:?}");
        // but not another target or k class
        assert_eq!(c.choose(Bucket::of(0.95, 100, 500, 1000, 0.5), 0.95).scale, DEFAULT_SCALE);

        // all perfect: still a few measurements before the smallest scale
        let perfect = [1.0; N_SCALES];
        assert_eq!(calibrated(&vec![perfect; 40]).choose(b, 0.95).scale, SCALES[0]);
        // a target nothing reaches: the largest scale
        let short = [0.5; N_SCALES];
        assert_eq!(calibrated(&vec![short; 40]).choose(b, 0.95).scale, SCALES[N_SCALES - 1]);
    }

    #[test]
    fn a_margin_is_kept_on_noisy_measurements() {
        let b = Bucket::of(0.95, 10, 500, 1000, 0.5);
        // at scale 1 the mean is 0.955 but half the searches get 0.91: not enough margin
        let lo: [f64; N_SCALES] = std::array::from_fn(|i| if SCALES[i] < 1.0 { 0.8 } else if SCALES[i] < 2.0 { 0.91 } else { 1.0 });
        let hi: [f64; N_SCALES] = std::array::from_fn(|i| if SCALES[i] < 1.0 { 0.8 } else { 1.0 });
        let curves: Vec<_> = (0..20).map(|i| if i % 2 == 0 { lo } else { hi }).collect();
        assert_eq!(calibrated(&curves).choose(b, 0.95).scale, 2.0);
    }

    #[test]
    fn measurements_survive_export_and_import() {
        let x: [f64; N_SCALES] = std::array::from_fn(|i| if SCALES[i] < 1.4 { 0.9 } else { 1.0 });
        let mut c = calibrated(&vec![x; 40]);
        assert_eq!(c.unsaved, 40);
        let rows = c.export();
        assert_eq!(c.unsaved, 0);
        let bytes = postcard::to_allocvec(&rows).unwrap();
        let mut d = Calibration::default();
        d.import(postcard::from_bytes(&bytes).unwrap());
        let b = Bucket::of(0.95, 10, 500, 1000, 0.5);
        assert_eq!(d.choose(b, 0.95).scale, 1.4);
        assert_eq!(d.samples, 40);
        assert!(!d.should_sample(b), "bootstrap sampling is not repeated");
    }
}

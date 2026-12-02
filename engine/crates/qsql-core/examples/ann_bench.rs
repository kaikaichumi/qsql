//! Recall and latency of approximate dense search against the exact answer, on the acceptance
//! harness's synthetic layout (or random unit vectors), across selectivities and the
//! random / correlated / anti correlation modes.
//!
//! cargo run --release -p qsql-core --example ann_bench -- [n] [dim] [queries] [clustered|random] [target] [spread scale] [cluster size]

use std::time::Instant;

use qsql_core::*;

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
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn normalize(v: Vec<f64>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    v.into_iter().map(|x| (x / n) as f32).collect()
}

fn pct(xs: &mut [f64], p: f64) -> f64 {
    xs.sort_by(f64::total_cmp);
    if xs.is_empty() {
        return f64::NAN;
    }
    xs[((xs.len() - 1) as f64 * p / 100.0).round() as usize]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).map_or(100_000, |s| s.parse().unwrap());
    let dim: usize = args.get(2).map_or(1024, |s| s.parse().unwrap());
    let nq: usize = args.get(3).map_or(30, |s| s.parse().unwrap());
    let layout = args.get(4).map_or("clustered", String::as_str).to_string();
    let target: f64 = args.get(5).map_or(0.95, |s| s.parse().unwrap());
    // multiplies both spreads (0.8 for documents, 0.6 for queries); larger means looser clusters
    let scale: f64 = args.get(6).map_or(1.0, |s| s.parse().unwrap());
    // documents per cluster; the harness uses 200, real topics are often larger than a partition
    let cluster_size: usize = args.get(7).map_or(200, |s| s.parse().unwrap());

    let mut r = Rng(42);
    let n_clusters = (n / cluster_size).max(16);
    let centres: Vec<Vec<f64>> = (0..n_clusters).map(|_| normalize((0..dim).map(|_| r.normal()).collect()).into_iter().map(f64::from).collect()).collect();
    let sample = |spread: f64, cluster: usize, r: &mut Rng| -> Vec<f32> {
        if layout == "random" {
            normalize((0..dim).map(|_| r.normal()).collect())
        } else {
            normalize(centres[cluster].iter().map(|x| x + spread * scale * r.normal() / (dim as f64).sqrt()).collect())
        }
    };
    let t0 = Instant::now();
    let vectors: Vec<Vec<f32>> = (0..n).map(|_| { let c = r.below(n_clusters); sample(0.8, c, &mut r) }).collect();
    let focus: Vec<usize> = (0..4).map(|_| r.below(n_clusters)).collect();
    let queries: Vec<Vec<f32>> = (0..nq).map(|_| { let c = focus[r.below(4)]; sample(0.6, c, &mut r) }).collect();
    // correlated: closest to the focus clusters first; anti: farthest first
    let closeness: Vec<f64> = vectors
        .iter()
        .map(|v| focus.iter().map(|&f| centres[f].iter().zip(v).map(|(a, b)| a * *b as f64).sum::<f64>()).fold(f64::MIN, f64::max))
        .collect();
    let mut by_close: Vec<usize> = (0..n).collect();
    by_close.sort_by(|&a, &b| closeness[b].total_cmp(&closeness[a]).then(a.cmp(&b)));
    let mut rank_corr = vec![0i64; n];
    for (rank, &i) in by_close.iter().enumerate() {
        rank_corr[i] = rank as i64;
    }
    let mut perm: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        perm.swap(i, r.below(i + 1));
    }
    let mut rank_random = vec![0i64; n];
    for (rank, &i) in perm.iter().enumerate() {
        rank_random[i] = rank as i64;
    }
    eprintln!("generated {n} × {dim} ({layout}) in {:.1}s", t0.elapsed().as_secs_f64());

    let dir = tempfile::tempdir().unwrap();
    let schema = Schema {
        dim,
        attrs: vec![("r_random".into(), AttrType::Int), ("r_correlated".into(), AttrType::Int), ("r_anti".into(), AttrType::Int)],
        analyzer: "zh_tw".into(),
        stats_scope: StatsScope::Tenant,
    };
    let db = Database::create(dir.path().join("bench.qsql"), schema).unwrap();
    let t0 = Instant::now();
    for (b, part) in vectors.chunks(1000).enumerate() {
        db.begin().unwrap();
        for (j, v) in part.iter().enumerate() {
            let i = b * 1000 + j;
            db.put_document(DocumentInput {
                doc_id: format!("d{i:07}"),
                version: 1,
                tenant: "t".into(),
                acl: vec![],
                attrs: vec![
                    ("r_random".into(), AttrValue::Int(rank_random[i])),
                    ("r_correlated".into(), AttrValue::Int(rank_corr[i])),
                    ("r_anti".into(), AttrValue::Int(n as i64 - 1 - rank_corr[i])),
                ],
                chunks: vec![ChunkInput { ordinal: 0, text: String::new(), vector: v.clone() }],
            })
            .unwrap();
        }
        db.commit().unwrap();
    }
    let st = db.status();
    eprintln!(
        "loaded in {:.1}s: {} partitions (largest {}), {} splits, {} merges, {} moves",
        t0.elapsed().as_secs_f64(),
        st.ann.partitions,
        st.ann.largest_partition,
        st.ann.maintenance.splits,
        st.ann.maintenance.merges,
        st.ann.maintenance.moves
    );
    db.check().unwrap();

    let cells: Vec<(&str, f64)> =
        ["random", "correlated", "anti"].iter().flat_map(|&m| [0.001, 0.01, 0.1, 0.5, 1.0].map(move |s| (m, s))).filter(|&(m, s)| s < 1.0 || m == "random").collect();
    // Steady state: a kind of approximate search is answered exactly until background searches
    // have measured it ("measure before approximating"), so every cell is run once first and
    // the background calibration is given time to catch up. BENCH_COLD=1 skips this and shows
    // a fresh database.
    if std::env::var("BENCH_COLD").is_err() {
        let t = Instant::now();
        for &(mode, sel) in &cells {
            let filter = (sel < 1.0).then(|| db.parse_filter(&format!(r#"["lt", "r_{mode}", {}]"#, (n as f64 * sel).round() as i64)).unwrap());
            for k in [10, 100] {
                for q in &queries {
                    let q = Query { channel: Channel::Dense, k, principal: None, text: None, vector: Some(q.clone()), filter: filter.clone(), approx: Some(target), fusion: None, window: None };
                    db.search(&q).unwrap();
                }
            }
        }
        let mut last = db.status().ann.calibration_samples;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let now = db.status().ann.calibration_samples;
            if now == last {
                break;
            }
            last = now;
        }
        eprintln!("warm-up {:.1}s, {last} calibration samples", t.elapsed().as_secs_f64());
    }
    println!("mode        sel      k  method  recall  p5    est    geo    exact_p50 approx_p50 approx_p99  scanned  reranked");
    for mode in ["random", "correlated", "anti"] {
        for sel in [0.001, 0.01, 0.1, 0.5, 1.0] {
            if sel == 1.0 && mode != "random" {
                continue;
            }
            let t = (n as f64 * sel).round() as i64;
            let filter = (sel < 1.0).then(|| db.parse_filter(&format!(r#"["lt", "r_{mode}", {t}]"#)).unwrap());
            for k in [10, 100] {
                let (mut rec, mut est, mut ex_ms, mut ap_ms, mut scanned, mut reranked) = (vec![], vec![], vec![], vec![], vec![], vec![]);
                let mut geo = vec![];
                let mut via_index = 0usize;
                for q in &queries {
                    let mk = |approx| Query { channel: Channel::Dense, k, principal: None, text: None, vector: Some(q.clone()), filter: filter.clone(), approx, fusion: None, window: None };
                    let t1 = Instant::now();
                    let exact = db.search(&mk(None)).unwrap();
                    ex_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
                    let t1 = Instant::now();
                    let got = db.search(&mk(Some(target))).unwrap();
                    ap_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
                    let expected = exact.hits.len();
                    let kth = exact.hits.last().map_or(0.0, |h| h.score);
                    let good = got.hits.iter().filter(|h| h.score <= kth + 1e-6).count().min(expected);
                    assert_eq!(got.hits.len(), expected, "short answer: {}", got.strategy);
                    rec.push(if expected == 0 { 1.0 } else { good as f64 / expected as f64 });
                    est.push(got.estimated_recall);
                    geo.push(got.plan.geometric_recall.unwrap_or(1.0));
                    scanned.push(got.plan.members_scanned as f64 / n as f64);
                    reranked.push(got.plan.reranked as f64);
                    via_index += (got.plan.method == "ann") as usize;
                    // BENCH_TRACE=anti0.510 prints every query of the anti / 0.5 / k=10 row
                    if std::env::var("BENCH_TRACE").is_ok_and(|m| m == format!("{mode}{sel}{k}")) {
                        eprintln!("recall {:.2} est {:.3} | {}", rec.last().unwrap(), got.estimated_recall, got.strategy);
                    }
                }
                let mean = |xs: &[f64]| xs.iter().sum::<f64>() / xs.len() as f64;
                let method = if via_index == queries.len() { "ann".to_string() } else if via_index == 0 { "exact".to_string() } else { format!("ann{via_index}") };
                println!(
                    "{mode:<11} {sel:<7} {k:>3}  {method:<6}  {:.3}   {:.2}  {:.3}  {:.3}  {:>8.2}  {:>9.2}  {:>9.2}   {:>6.1}%  {:>7.0}",
                    mean(&rec),
                    pct(&mut rec.clone(), 5.0),
                    mean(&est),
                    mean(&geo),
                    pct(&mut ex_ms, 50.0),
                    pct(&mut ap_ms.clone(), 50.0),
                    pct(&mut ap_ms, 99.0),
                    100.0 * mean(&scanned),
                    mean(&reranked)
                );
            }
        }
    }
    let st = db.status();
    eprintln!("calibration samples {}, dropped {}", st.ann.calibration_samples, st.ann.shadow_dropped);
}

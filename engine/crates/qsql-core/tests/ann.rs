//! Milestone E2: the approximate index, column filters, ACL bitmaps and recall calibration.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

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

/// The acceptance harness's synthetic layout: unit vectors around random cluster centres.
fn clustered(r: &mut Rng, n: usize, dim: usize, centres: &[Vec<f64>], spread: f64) -> Vec<Vec<f32>> {
    (0..n)
        .map(|_| {
            let c = &centres[r.below(centres.len())];
            normalize(c.iter().map(|x| x + spread * r.normal() / (dim as f64).sqrt()).collect())
        })
        .collect()
}

fn centres(r: &mut Rng, k: usize, dim: usize) -> Vec<Vec<f64>> {
    (0..k).map(|_| normalize((0..dim).map(|_| r.normal()).collect()).into_iter().map(f64::from).collect()).collect()
}

fn random_units(r: &mut Rng, n: usize, dim: usize) -> Vec<Vec<f32>> {
    (0..n).map(|_| normalize((0..dim).map(|_| r.normal()).collect())).collect()
}

fn schema(dim: usize) -> Schema {
    Schema { dim, attrs: vec![("n".into(), AttrType::Int), ("cat".into(), AttrType::Text)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn attrs(i: usize) -> Vec<AttrValue> {
    vec![AttrValue::Int(i as i64), AttrValue::Text(format!("c{}", i % 7))]
}

fn tenant(i: usize) -> String {
    format!("t{}", i % 5)
}

fn acl(i: usize) -> Vec<String> {
    let mut g = vec!["all".to_string()];
    if i.is_multiple_of(10) {
        g.push("tenth".into());
    }
    g
}

fn put(db: &Database, i: usize, version: i64, v: &[f32]) {
    let a = attrs(i);
    db.put_document(DocumentInput {
        doc_id: format!("d{i:06}"),
        version,
        tenant: tenant(i),
        acl: acl(i),
        attrs: vec![("n".into(), a[0].clone()), ("cat".into(), a[1].clone())],
        chunks: vec![ChunkInput { ordinal: 0, text: format!("詞{} 共同", i % 50), vector: v.to_vec() }],
    })
    .unwrap();
}

fn load(db: &Database, vectors: &[Vec<f32>], batch: usize) {
    for (b, part) in vectors.chunks(batch).enumerate() {
        db.begin().unwrap();
        for (j, v) in part.iter().enumerate() {
            put(db, b * batch + j, 1, v);
        }
        if b == 0 {
            db.set_membership("everyone", &["all".into()]).unwrap();
            db.set_membership("tenth", &["tenth".into()]).unwrap();
        }
        db.commit().unwrap();
    }
}

fn search(db: &Database, k: usize, approx: Option<f64>, principal: Option<&str>, v: &[f32], filter: Option<&str>) -> SearchOutcome {
    let filter = filter.map(|f| db.parse_filter(f).unwrap());
    let q = Query { channel: Channel::Dense, k, principal: principal.map(String::from), text: None, vector: Some(v.to_vec()), filter, approx, fusion: None, window: None };
    db.search(&q).unwrap()
}

/// Tie-tolerant recall, as the acceptance tests score it.
fn recall(exact: &SearchOutcome, got: &SearchOutcome) -> f64 {
    let expected = exact.hits.len();
    if expected == 0 {
        return 1.0;
    }
    let kth = exact.hits[expected - 1].score;
    got.hits.iter().filter(|h| h.score <= kth + 1e-6).count().min(expected) as f64 / expected as f64
}

#[test]
fn column_filters_match_row_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("f.qsql"), schema(8)).unwrap();
    let mut r = Rng(1);
    let vs = random_units(&mut r, 500, 8);
    load(&db, &vs, 200);
    let s = db.schema();
    for f in [
        r#"["eq", "n", 42]"#,
        r#"["ne", "n", 42]"#,
        r#"["lt", "n", 100]"#,
        r#"["le", "n", 100]"#,
        r#"["gt", "n", 450]"#,
        r#"["ge", "n", 450]"#,
        r#"["in", "n", [1, 7, 499, 9999]]"#,
        r#"["eq", "cat", "c3"]"#,
        r#"["lt", "cat", "c2"]"#,
        r#"["in", "cat", ["c1", "c6", "nosuch"]]"#,
        r#"["eq", "tenant", "t2"]"#,
        r#"["in", "tenant", ["t0", "t4"]]"#,
        r#"["and", ["ge", "n", 100], ["or", ["eq", "cat", "c0"], ["not", ["lt", "tenant", "t3"]]]]"#,
        r#"["not", ["in", "n", []]]"#,
    ] {
        let filter = Filter::parse(f, &s).unwrap();
        let expected: BTreeSet<String> = (0..500).filter(|&i| filter.eval(&attrs(i), &tenant(i))).map(|i| format!("d{i:06}")).collect();
        let got: BTreeSet<String> = search(&db, 1000, None, None, &vs[0], Some(f)).hits.into_iter().map(|h| h.doc_id).collect();
        assert_eq!(got, expected, "filter {f}");
    }
}

#[test]
fn approximate_search_never_falls_short_and_reports_its_plan() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("a.qsql"), schema(64)).unwrap();
    let mut r = Rng(2);
    let cs = centres(&mut r, 150, 64);
    let vs = clustered(&mut r, 30_000, 64, &cs, 0.8);
    load(&db, &vs, 2000);
    db.check().unwrap();
    let st = db.status();
    assert!(st.ann.partitions >= 30 && st.ann.indexed == 30_000 && st.ann.largest_partition <= 1024, "{:?}", st.ann);

    let queries = clustered(&mut r, 20, 64, &cs, 0.6);
    let cases = [
        (10, None, None, "ann"),
        (100, None, None, "ann"),
        // 3,000 and 4,300 eligible at 64 dimensions: the cost model's two estimates are close,
        // so either method may win; the plan must show both
        (10, Some("tenth"), None, "either"),
        (10, None, Some(r#"["eq", "cat", "c3"]"#), "either"),
        (10, Some("everyone"), Some(r#"["lt", "n", 100]"#), "exact"), // 100 eligible
    ];
    // measure before approximating: a kind of search is answered exactly until background
    // searches have measured it
    let first = search(&db, 10, Some(0.95), None, &queries[0], None);
    assert_eq!(first.plan.method, "exact", "{}", first.strategy);
    assert!(first.strategy.contains("not been measured"), "{}", first.strategy);
    for q in &queries {
        for &(k, principal, filter, _) in &cases {
            search(&db, k, Some(0.95), principal, q, filter);
        }
    }
    settle(&db);
    let mut recalls = Vec::new();
    for q in &queries {
        for &(k, principal, filter, method) in &cases {
            let exact = search(&db, k, None, principal, q, filter);
            let got = search(&db, k, Some(0.95), principal, q, filter);
            assert!(got.plan.ann_estimate_us.is_some() && got.plan.exact_estimate_us.is_some(), "{}", got.strategy);
            let method = if method == "either" { got.plan.method } else { method };
            assert_eq!(got.plan.method, method, "{}", got.strategy);
            assert_eq!(got.hits.len(), exact.hits.len(), "short answer: {}", got.strategy);
            assert!(got.estimated_recall > 0.0 && got.estimated_recall <= 1.0);
            if method == "exact" {
                assert_eq!(got.hits, exact.hits);
            } else {
                assert!(got.plan.eligible_scanned < got.plan.eligible || got.plan.complete, "{}", got.strategy);
            }
            recalls.push(recall(&exact, &got));
        }
    }
    let mean = recalls.iter().sum::<f64>() / recalls.len() as f64;
    assert!(mean >= 0.95, "mean recall {mean}");
    // a target of 1 is the exact answer
    let one = search(&db, 10, Some(1.0), None, &queries[0], None);
    assert_eq!(one.plan.method, "exact");
    assert_eq!(one.hits, search(&db, 10, None, None, &queries[0], None).hits);
}

#[test]
fn contrast_compares_neighbours_with_the_whole_index() {
    // High-dimensional clusters larger than a partition: the nearest partitions hold only the
    // query's own cluster, whose members are all about as far as its k-th neighbour, yet the
    // neighbours are much closer than the rest of the data and the index finds them.
    let dir = tempfile::tempdir().unwrap();
    let dim = 512;
    let db = Database::create(dir.path().join("t.qsql"), schema(dim)).unwrap();
    let mut r = Rng(6);
    // Twelve clusters, so that the index is clearly cheaper than the exact scan on any
    // machine: the cost model prices the exact scan by the threads it would use. With six
    // clusters (9,000 chunks) the two estimates were a hundredth apart where the scan had
    // five threads (376 µs against 375), and the test failed there now and then with an
    // exact answer where it expects the index. With twelve they are some 40% apart.
    let cs = centres(&mut r, 12, dim);
    // cluster c holds documents 1500c .. 1500(c + 1)
    let vs: Vec<Vec<f32>> = cs.iter().flat_map(|c| clustered(&mut r, 1500, dim, std::slice::from_ref(c), 0.8)).collect();
    load(&db, &vs, 3000);
    db.check().unwrap();
    assert!(db.status().ann.partitions >= 12, "{:?}", db.status().ann);
    let mut recalls = Vec::new();
    let queries = clustered(&mut r, 10, dim, &cs[..1], 0.6);
    // measure before approximating
    for q in &queries {
        search(&db, 10, Some(0.95), None, q, None);
    }
    settle(&db);
    for q in queries {
        let got = search(&db, 10, Some(0.95), None, &q, None);
        assert_eq!(got.plan.method, "ann", "{}", got.strategy);
        assert!(got.plan.contrast.unwrap() < 0.7, "{}", got.strategy);
        recalls.push(recall(&search(&db, 10, None, None, &q, None), &got));
        // without the query's own cluster every chunk is about equally far: answered exactly
        let other = r#"["ge", "n", 1500]"#;
        let flat = search(&db, 10, Some(0.95), None, &q, Some(other));
        assert_eq!(flat.plan.method, "exact", "{}", flat.strategy);
        assert_eq!(flat.hits, search(&db, 10, None, None, &q, Some(other)).hits);
    }
    let mean = recalls.iter().sum::<f64>() / recalls.len() as f64;
    assert!(mean >= 0.95, "mean recall {mean}");
}

#[test]
fn index_stays_consistent_through_updates_deletes_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("u.qsql");
    let mut r = Rng(3);
    let cs = centres(&mut r, 40, 32);
    let vs = clustered(&mut r, 6000, 32, &cs, 0.8);
    let moved = clustered(&mut r, 2000, 32, &cs, 0.8);
    let queries = clustered(&mut r, 10, 32, &cs, 0.6);
    let before: Vec<(Option<f64>, Vec<Hit>)>;
    let parts;
    {
        let db = Database::create(&path, schema(32)).unwrap();
        load(&db, &vs, 1500);
        db.begin().unwrap();
        for (i, v) in moved.iter().enumerate() {
            put(&db, i * 3, 2, v); // new versions with new vectors
        }
        db.commit().unwrap();
        db.begin().unwrap();
        for i in (1..6000).step_by(4) {
            db.delete_document(&format!("d{i:06}")).unwrap();
        }
        db.commit().unwrap();
        db.check().unwrap();
        let mut dense = db.scan("dense").unwrap();
        dense.sort();
        let mut base = db.scan("base").unwrap();
        base.sort();
        assert_eq!(dense, base, "the approximate index must hold exactly the live chunks");
        assert!(db.status().ann.maintenance.splits > 0);
        // approximate answers depend on the stopping scale the calibration has learned, like a
        // plan on the optimizer's statistics: let it settle before comparing
        for _ in 0..6 {
            for q in &queries {
                search(&db, 10, Some(0.9), Some("everyone"), q, None);
            }
            settle(&db);
        }
        before = queries.iter().map(|q| search(&db, 10, Some(0.9), Some("everyone"), q, None)).map(|o| (o.plan.stop_scale, o.hits)).collect();
        parts = db.status().ann.partitions;
    }
    let db = Database::open(&path).unwrap();
    db.check().unwrap();
    assert_eq!(db.status().ann.partitions, parts);
    let after: Vec<(Option<f64>, Vec<Hit>)> =
        queries.iter().map(|q| search(&db, 10, Some(0.9), Some("everyone"), q, None)).map(|o| (o.plan.stop_scale, o.hits)).collect();
    let same_scale = before.iter().zip(&after).filter(|(b, a)| b.0 == a.0).count();
    // the searches before closing are themselves measured, so a kind near a threshold may
    // move to the next scale; most do not
    assert!(same_scale >= 5, "the persisted calibration should mostly give the same stopping scale: {same_scale} of 10");
    for (b, a) in before.iter().zip(&after) {
        if b.0 == a.0 {
            assert_eq!(b.1, a.1, "approximate answers at the same scale must be reproducible after reopening");
        }
    }
}

/// Wait until the background calibration has recorded everything queued so far.
fn settle(db: &Database) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = db.status().ann.calibration_samples;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let now = db.status().ann.calibration_samples;
        if now == last || Instant::now() > deadline {
            return;
        }
        last = now;
    }
}

#[test]
fn why_not_explains_an_ann_miss() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("w.qsql"), schema(64)).unwrap();
    // clustered, so that the index is cheaper than an exact scan even once the calibration
    // has measured how far a search must go (on unstructured vectors it is not)
    let mut r = Rng(4);
    let cs = centres(&mut r, 100, 64);
    let vs = clustered(&mut r, 20_000, 64, &cs, 1.0);
    load(&db, &vs, 5000);
    let ask = |q: &[f32], cid: &str| {
        let query = Query { channel: Channel::Dense, k: 10, principal: Some("everyone".into()), text: None, vector: Some(q.to_vec()), filter: None, approx: Some(0.3), fusion: None, window: None };
        db.why_not(&query, cid).unwrap()
    };
    let (mut misses, mut via_index) = (0, 0);
    let queries = clustered(&mut r, 30, 64, &cs, 1.0);
    for q in &queries {
        search(&db, 10, Some(0.3), Some("everyone"), q, None);
    }
    settle(&db);
    for q in queries {
        let exact = search(&db, 10, None, Some("everyone"), &q, None);
        let got = search(&db, 10, Some(0.3), Some("everyone"), &q, None);
        via_index += (got.plan.method == "ann") as usize;
        let returned: BTreeSet<&str> = got.hits.iter().map(|h| h.chunk_id.as_str()).collect();
        for (rank, h) in exact.hits.iter().enumerate() {
            let w = ask(&q, &h.chunk_id);
            if returned.contains(h.chunk_id.as_str()) {
                assert_eq!(w.stage, "RETURNED");
            } else {
                assert_eq!(w.stage, "ANN_MISS", "{w:?}");
                assert_eq!(w.detail.as_ref().unwrap()["exact_rank"], rank + 1);
                misses += 1;
            }
        }
    }
    assert!(via_index >= 10, "only {via_index} of 30 searches used the index");
    assert!(misses > 0, "a target recall of 0.3 should miss something");
}

#[test]
fn recall_estimates_are_measured_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("c.qsql"), schema(64)).unwrap();
    let mut r = Rng(5);
    let cs = centres(&mut r, 100, 64);
    let vs = clustered(&mut r, 20_000, 64, &cs, 1.0);
    load(&db, &vs, 5000);
    let queries = clustered(&mut r, 40, 64, &cs, 1.0);
    // a first round is measured in the background (answers priced out as exact included)
    for q in &queries {
        search(&db, 10, Some(0.8), None, q, None);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while db.status().ann.calibration_samples < 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(db.status().ann.calibration_samples >= 8, "{:?}", db.status().ann);
    // the second round runs at the learned scale and reports what was measured for it
    let (mut measured, mut est) = (Vec::new(), Vec::new());
    for q in &queries {
        let o = search(&db, 10, Some(0.8), None, q, None);
        if o.plan.method != "ann" {
            continue;
        }
        assert!(o.plan.calibration_samples > 0 || o.plan.complete || o.plan.certified, "{}", o.strategy);
        assert!(o.plan.stop_scale.is_some(), "{}", o.strategy);
        measured.push(recall(&search(&db, 10, None, None, q, None), &o));
        est.push(o.estimated_recall);
    }
    assert!(measured.len() >= 10, "only {} of 40 searches used the index", measured.len());
    let n = measured.len() as f64;
    let (m, e) = (measured.iter().sum::<f64>() / n, est.iter().sum::<f64>() / n);
    assert!((m - e).abs() <= 0.1, "estimated {e:.3} vs measured {m:.3}");
    assert!(m >= 0.8 - 0.05, "measured {m:.3} at a target of 0.8");
    // the geometric estimate is reported next to the scan model's
    let o = search(&db, 10, Some(0.8), None, &queries[0], None);
    assert!(o.plan.geometric_recall.is_some_and(|g| (0.0..=1.0).contains(&g)), "{}", o.strategy);

    // E3: the measurements survive a close and reopen, so the next session is calibrated at once
    let samples = db.status().ann.calibration_samples;
    let path = db.path().to_path_buf();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert!(db.status().ann.calibration_samples >= samples, "{:?} after reopen, {samples} before", db.status().ann);
    let o = search(&db, 10, Some(0.8), None, &queries[0], None);
    assert!(o.plan.calibration_samples > 0 || o.plan.complete || o.plan.certified, "{}", o.strategy);
}

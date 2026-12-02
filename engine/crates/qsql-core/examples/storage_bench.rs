//! Storage at scale: load N clustered vectors, close, reopen under a memory budget, and time
//! cold and warm queries.
//!
//!   cargo run --release -p qsql-core --example storage_bench -- <n> <dim> [budget_mb] [path]
//!
//! Reports the load (commits and checkpoints), the close (final checkpoint), the open time,
//! the file size, the engine's own memory accounting, and p50 latencies of exact, approximate,
//! lexical and hybrid queries right after the open (cold pool) and again (warm).

use std::time::Instant;

use qsql_core::*;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn unit(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

fn gauss(s: &mut u64) -> f32 {
    (0..4).map(|_| (splitmix(s) >> 40) as f32 / (1u64 << 24) as f32 - 0.5).sum()
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let n: usize = args.first().map_or(100_000, |s| s.parse().unwrap());
    let dim: usize = args.get(1).map_or(1024, |s| s.parse().unwrap());
    let budget_mb: Option<usize> = args.get(2).and_then(|s| s.parse().ok()).filter(|&b| b > 0);
    let path = args.get(3).cloned().unwrap_or_else(|| std::env::temp_dir().join(format!("storage_bench_{n}_{dim}.qsql")).to_string_lossy().to_string());
    let _ = std::fs::remove_file(&path);
    let clusters = (n / 1000).clamp(16, 4096);
    let mut s = 42u64;
    let centres: Vec<Vec<f32>> = (0..clusters)
        .map(|_| {
            let mut c: Vec<f32> = (0..dim).map(|_| gauss(&mut s)).collect();
            unit(&mut c);
            c
        })
        .collect();
    let vector = |i: usize, s: &mut u64| {
        let c = &centres[i % clusters];
        let mut v: Vec<f32> = c.iter().map(|a| a + 0.3 * gauss(s)).collect();
        unit(&mut v);
        v
    };
    let words = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa"];
    let schema = Schema { dim, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
    let options = Options { memory_budget: budget_mb.map(|m| m << 20), checkpoint_bytes: None, io: None, ..Options::default() };
    println!("n {n}, dim {dim}, budget {:?} MB, file {path}", budget_mb);

    let t0 = Instant::now();
    {
        let db = Database::create_with(&path, schema, options.clone()).unwrap();
        let batch = 1000;
        for b in 0..n.div_ceil(batch) {
            db.begin().unwrap();
            for i in b * batch..((b + 1) * batch).min(n) {
                let text = format!("{} {} {} w{}", words[i % 10], words[(i / 7) % 10], words[(i / 13) % 10], i % 97);
                let doc = DocumentInput {
                    doc_id: format!("d{i}"),
                    version: 1,
                    tenant: "t".into(),
                    acl: vec!["g".into()],
                    attrs: vec![("n".into(), AttrValue::Int(i as i64))],
                    chunks: vec![ChunkInput { ordinal: 0, text, vector: vector(i, &mut s) }],
                };
                db.put_document(doc).unwrap();
            }
            db.commit().unwrap();
            if (b + 1) % 100 == 0 {
                let st = db.status();
                eprintln!("  {} docs, {:.0} s, {} checkpoints, resident {} MB, pool {} pages", (b + 1) * batch, t0.elapsed().as_secs_f64(), st.storage.checkpoints, st.storage.resident_bytes >> 20, st.storage.pool_pages);
            }
        }
        let load = t0.elapsed().as_secs_f64();
        let st = db.status();
        println!("load: {load:.1} s ({:.0} docs/s), {} checkpoints, {} partitions", n as f64 / load, st.storage.checkpoints, st.ann.partitions);
        let t1 = Instant::now();
        drop(db);
        println!("close (final checkpoint): {:.2} s", t1.elapsed().as_secs_f64());
    }
    let size = std::fs::metadata(&path).unwrap().len();
    println!("file: {:.1} MB ({:.0} bytes per chunk)", size as f64 / (1 << 20) as f64, size as f64 / n as f64);

    let t2 = Instant::now();
    let db = Database::open_with(&path, options).unwrap();
    let open = t2.elapsed().as_secs_f64();
    let st = db.status();
    println!("open: {open:.3} s; {} chunks, resident estimate {} MB, pool budget {} MB, log to replay {} bytes", st.chunks, st.storage.resident_bytes >> 20, (st.storage.pool_budget_pages * 16) >> 10, st.storage.wal_bytes_since_checkpoint);

    let filter = db.parse_filter(&format!(r#"["lt", "n", {}]"#, n / 10)).unwrap();
    let mut qs = Vec::new();
    for i in 0..40 {
        let v = vector(i * 7919 % n, &mut s);
        let text = format!("{} {} w{}", words[i % 10], words[(i * 3) % 10], (i * 11) % 97);
        qs.push((v, text));
    }
    let kinds: Vec<(&str, Box<dyn Fn(&(Vec<f32>, String)) -> Query>)> = vec![
        ("dense exact k=10", Box::new(|q| Query { channel: Channel::Dense, k: 10, principal: None, text: None, vector: Some(q.0.clone()), filter: None, approx: None, fusion: None, window: None })),
        ("dense approx 0.95 k=10", Box::new(|q| Query { channel: Channel::Dense, k: 10, principal: None, text: None, vector: Some(q.0.clone()), filter: None, approx: Some(0.95), fusion: None, window: None })),
        ("dense exact 10% filter", Box::new(|q| Query { channel: Channel::Dense, k: 10, principal: None, text: None, vector: Some(q.0.clone()), filter: Some(filter.clone()), approx: None, fusion: None, window: None })),
        ("lexical k=10", Box::new(|q| Query { channel: Channel::Lexical, k: 10, principal: None, text: Some(q.1.clone()), vector: None, filter: None, approx: None, fusion: None, window: None })),
        ("hybrid k=10", Box::new(|q| Query { channel: Channel::Hybrid, k: 10, principal: None, text: Some(q.1.clone()), vector: Some(q.0.clone()), filter: None, approx: None, fusion: None, window: None })),
    ];
    println!("| query | cold p50 ms | cold p90 ms | warm p50 ms | warm p90 ms | method (warm) |");
    println!("|---|---|---|---|---|---|");
    for (name, mk) in &kinds {
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        let mut methods = std::collections::BTreeMap::new();
        for pass in 0..2 {
            for q in &qs {
                let query = mk(q);
                let t = Instant::now();
                let out = db.search(&query).unwrap();
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if pass == 0 {
                    cold.push(ms);
                } else {
                    warm.push(ms);
                    *methods.entry(out.plan.method).or_insert(0) += 1;
                }
            }
        }
        println!("| {name} | {:.2} | {:.2} | {:.2} | {:.2} | {:?} |", pct(&mut cold, 0.5), pct(&mut cold, 0.9), pct(&mut warm, 0.5), pct(&mut warm, 0.9), methods);
    }
    let st = db.status();
    println!("after queries: resident estimate {} MB, pool {} of {} pages ({} MB), hits {}, misses {}", st.storage.resident_bytes >> 20, st.storage.pool_pages, st.storage.pool_budget_pages, (st.storage.pool_pages * 16) >> 10, st.storage.pool_hits, st.storage.pool_misses);
}

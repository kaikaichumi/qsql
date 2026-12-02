//! BM25 latency on real zh-TW passages and questions.
//!
//!   cargo run --release -p qsql-core --example bm25_bench -- <passages.jsonl>... -- <queries.jsonl> [n_queries] [split]
//!
//! Passages: {"passage_id", "text"} per line; queries: {"query_id", "text", "split"}. Vectors
//! are dummies (dim 4), so only the lexical index is exercised. Reports p50 / mean / p99 and
//! how much of the postings were walked, at k = 10, 100 and 200, with and without a 10% filter.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use qsql_core::*;

fn read_jsonl(path: &str) -> impl Iterator<Item = serde_json::Value> {
    let f = std::fs::File::open(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    BufReader::new(f).lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(&l).expect("json"))
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sep = args.iter().position(|a| a == "--").expect("-- before the queries file");
    let passages = &args[..sep];
    let queries_path = &args[sep + 1];
    let n_queries: usize = args.get(sep + 2).map_or(2000, |s| s.parse().unwrap());
    let split = args.get(sep + 3).cloned().unwrap_or_else(|| "dev".into());
    let dir = std::env::temp_dir().join(format!("bm25_bench_{}.qsql", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    let schema = Schema { dim: 4, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
    let budget: Option<usize> = std::env::var("BENCH_BUDGET_MB").ok().and_then(|s| s.parse::<usize>().ok()).filter(|&b| b > 0).map(|m| m << 20);
    let db = Database::create_with(&dir, schema, Options { memory_budget: budget, ..Options::default() }).unwrap();
    let t0 = Instant::now();
    let mut n = 0i64;
    // BENCH_REPEAT: load the passages this many times (under different names), for a larger corpus
    let repeat: usize = std::env::var("BENCH_REPEAT").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for (round, path) in (0..repeat).flat_map(|r| passages.iter().map(move |p| (r, p))) {
        db.begin().unwrap();
        for row in read_jsonl(path) {
            let doc = DocumentInput {
                doc_id: if round == 0 { row["passage_id"].as_str().unwrap().to_string() } else { format!("{}~{round}", row["passage_id"].as_str().unwrap()) },
                version: 1,
                tenant: "t".into(),
                acl: vec![],
                attrs: vec![("n".into(), AttrValue::Int(n))],
                chunks: vec![ChunkInput { ordinal: 0, text: row["text"].as_str().unwrap_or("").to_string(), vector: vec![1.0, 0.0, 0.0, 0.0] }],
            };
            db.put_document(doc).unwrap();
            n += 1;
            if n % 5000 == 0 {
                db.commit().unwrap();
                db.begin().unwrap();
            }
        }
        db.commit().unwrap();
    }
    eprintln!("{n} passages loaded in {:.0} s", t0.elapsed().as_secs_f64());
    {
        let st = db.status();
        eprintln!(
            "engine: {} terms; resident {:.1} MB measured, {:.1} MB estimated, dirty {:.1} MB, live heap {:.1} MB, file {} pages",
            st.terms,
            st.storage.resident_bytes as f64 / (1 << 20) as f64,
            st.storage.estimated_resident_bytes as f64 / (1 << 20) as f64,
            st.storage.dirty_bytes as f64 / (1 << 20) as f64,
            qsql_core::alloc::live_bytes() as f64 / (1 << 20) as f64,
            st.storage.pages
        );
    }
    let queries: Vec<String> = read_jsonl(queries_path)
        .filter(|q| q["split"].as_str() == Some(&split))
        .map(|q| q["text"].as_str().unwrap().to_string())
        .take(n_queries)
        .collect();
    eprintln!("{} queries ({split})", queries.len());
    db.checkpoint().unwrap();
    {
        let st = db.status();
        eprintln!("after checkpoint: resident {:.1} MB measured, {:.1} MB estimated, live heap {:.1} MB", st.storage.resident_bytes as f64 / (1 << 20) as f64, st.storage.estimated_resident_bytes as f64 / (1 << 20) as f64, qsql_core::alloc::live_bytes() as f64 / (1 << 20) as f64);
    }
    let filter = db.parse_filter(r#"["lt", "n", 36728]"#).unwrap();
    println!("| k | filter | p50 ms | mean ms | p99 ms | postings | walked | lookups | candidates | survivors | scored | method |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for &k in &[10usize, 100, 200] {
        for filtered in [false, true] {
            let mut ms = Vec::new();
            let (mut walked, mut postings, mut cands, mut scored, mut lookups, mut survivors) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
            let mut methods = std::collections::BTreeMap::new();
            // warm-up: the first 50 queries, or (BENCH_PASSES=2) every query once, so the
            // second pass measures the steady state with every term's runs already loaded
            let warm: usize = if std::env::var("BENCH_PASSES").ok().as_deref() == Some("2") { queries.len() } else { 50 };
            for text in queries.iter().take(warm) {
                let q = Query { channel: Channel::Lexical, k, principal: None, text: Some(text.clone()), vector: None, filter: filtered.then(|| filter.clone()), approx: None, fusion: None, window: None };
                db.search(&q).unwrap();
            }
            for text in &queries {
                let q = Query { channel: Channel::Lexical, k, principal: None, text: Some(text.clone()), vector: None, filter: filtered.then(|| filter.clone()), approx: None, fusion: None, window: None };
                let t = Instant::now();
                let out = db.search(&q).unwrap();
                ms.push(t.elapsed().as_secs_f64() * 1000.0);
                walked += out.plan.postings_walked;
                lookups += out.plan.lookups;
                survivors += out.plan.survivors;
                postings += out.plan.postings;
                cands += out.plan.candidates;
                scored += out.plan.scored;
                *methods.entry(out.plan.reason).or_insert(0usize) += 1;
            }
            let mean = ms.iter().sum::<f64>() / ms.len() as f64;
            let nq = ms.len();
            println!(
                "| {k} | {} | {:.2} | {:.2} | {:.2} | {} | {} | {} | {} | {} | {} | {:?} |",
                if filtered { "10%" } else { "none" },
                pct(&mut ms, 0.5),
                mean,
                pct(&mut ms, 0.99),
                postings / nq,
                walked / nq,
                lookups / nq,
                cands / nq,
                survivors / nq,
                scored / nq,
                methods
            );
        }
    }
    drop(db);
    let _ = std::fs::remove_file(&dir);
}

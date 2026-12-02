//! Where the time of a write into a table with a retrieval index goes, and where the bytes of
//! the file go.
//!
//!     cargo run --release -p qsql-core --features prof --example write_profile
//!
//! BENCH_CORPUS: a JSONL file of passages ({"title", "text"} per line); BENCH_ROWS (default
//! 50000), BENCH_DIM (0: a lexical index only), BENCH_BUDGET_MB (none), BENCH_TXN (rows per
//! transaction, 5000), BENCH_DIR.

use std::time::Instant;

use qsql_core::*;

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn read_jsonl(path: &str, limit: usize) -> Vec<(String, String)> {
    use std::io::BufRead;
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap_or_else(|e| panic!("{path}: {e}")));
    let mut out = Vec::new();
    for line in file.lines() {
        let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        out.push((v["title"].as_str().unwrap_or("").to_string(), v["text"].as_str().unwrap_or("").to_string()));
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn rand(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (*x ^ (*x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn vector(dim: usize, x: &mut u64) -> Vec<f32> {
    let v: Vec<f32> = (0..dim).map(|_| (rand(x) % 2001) as f32 / 1000.0 - 1.0).collect();
    let n = v.iter().map(|a| a * a).sum::<f32>().sqrt();
    v.iter().map(|a| a / n).collect()
}

fn main() {
    let (n, dim, per_txn) = (env("BENCH_ROWS", 50_000), env("BENCH_DIM", 0), env("BENCH_TXN", 5000));
    let budget = std::env::var("BENCH_BUDGET_MB").ok().and_then(|v| v.parse::<usize>().ok()).map(|mb| mb << 20);
    let dir = std::env::var("BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("qsql-write-profile"));
    std::fs::create_dir_all(&dir).unwrap();
    let corpus = read_jsonl(&std::env::var("BENCH_CORPUS").expect("BENCH_CORPUS: a JSONL file of passages"), n);
    let n = n.min(corpus.len());
    let chars: usize = corpus.iter().map(|c| c.0.chars().count() + c.1.chars().count()).sum();
    println!("rows {n}, {} characters on average, dim {dim}, budget {:?} MB, {per_txn} rows per transaction", chars / n, budget.map(|b| b >> 20));

    let path = dir.join("profile.qsql");
    let _ = std::fs::remove_file(&path);
    let options = Options { memory_budget: budget, manual_embedding: true, ..Options::default() };
    let db = Database::create_with(&path, Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, options).unwrap();
    let emb = if dim > 0 { format!(", emb VECTOR({dim})") } else { String::new() };
    db.sql(&format!("CREATE TABLE articles (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT NOT NULL, year INTEGER NOT NULL{emb})"), &[]).unwrap();
    let vec_clause = if dim > 0 { " VECTOR emb" } else { "" };
    db.sql(&format!("CREATE RETRIEVAL INDEX ri ON articles (title, body){vec_clause} FILTER (dept, year)"), &[]).unwrap();
    let insert = if dim > 0 { "INSERT INTO articles VALUES ($1, $2, $3, $4, $5, $6)" } else { "INSERT INTO articles VALUES ($1, $2, $3, $4, $5)" };

    prof::reset();
    let mut x = 7u64;
    let t = Instant::now();
    let mut statements = 0.0;
    let mut commits = 0.0;
    for start in (0..n).step_by(per_txn) {
        db.sql("BEGIN", &[]).unwrap();
        let s = Instant::now();
        for i in start..(start + per_txn).min(n) {
            let (title, text) = &corpus[i];
            let mut row = vec![Value::Int(i as i64), Value::Text(title.clone()), Value::Text(text.clone()), Value::Text(format!("d{}", i % 10)), Value::Int(2000 + (i % 25) as i64)];
            if dim > 0 {
                row.push(Value::Vector(vector(dim, &mut x)));
            }
            db.sql(insert, &row).unwrap();
        }
        statements += s.elapsed().as_secs_f64();
        let c = Instant::now();
        db.sql("COMMIT", &[]).unwrap();
        commits += c.elapsed().as_secs_f64();
    }
    let total = t.elapsed().as_secs_f64();
    let per = |s: f64| s * 1e6 / n as f64;
    println!("\n{:.0} rows/s; per row {:.1} µs: statements {:.1}, commits {:.1}\n", n as f64 / total, per(total), per(statements), per(commits));
    print!("{}", prof::report(n));

    prof::reset();
    let t = Instant::now();
    db.checkpoint().unwrap();
    println!("\nfinal checkpoint {:.2} s; file {} MB", t.elapsed().as_secs_f64(), std::fs::metadata(&path).unwrap().len() >> 20);
    print!("{}", prof::report(n));
    println!("\n{}", db.storage_report());

    // rewriting the text of 2,000 rows: the old chunks go, new ones come
    prof::reset();
    let t = Instant::now();
    db.sql("UPDATE articles SET body = body || '補充說明。' WHERE id < 2000", &[]).unwrap();
    println!("update of the text of 2,000 rows: {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    print!("{}", prof::report(2000));
    let t = Instant::now();
    db.check().unwrap();
    println!("check: {:.2} s", t.elapsed().as_secs_f64());
}

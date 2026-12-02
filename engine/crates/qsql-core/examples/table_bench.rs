//! Relational tables (E7): load, lookups, scans, joins, and a retrieval joined to a table.
//!
//! BENCH_ROWS (default 1,000,000) rows of about 250 bytes; BENCH_DOCS (default 100,000)
//! documents of one 64-dimensional chunk with a row each in a table; BENCH_BUDGET_MB runs
//! under a memory budget. Prints one line per measurement.

use std::time::Instant;

use qsql_core::{AttrType, Database, Options, Schema, StatsScope, Value};

fn rand(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn p50(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Median time of `f` over `n` calls, in microseconds.
fn time(n: usize, mut f: impl FnMut(usize)) -> f64 {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = Instant::now();
        f(i);
        out.push(t.elapsed().as_secs_f64() * 1e6);
    }
    p50(out)
}

fn main() {
    let rows = env("BENCH_ROWS", 1_000_000);
    let docs = env("BENCH_DOCS", 100_000);
    let budget = std::env::var("BENCH_BUDGET_MB").ok().and_then(|v| v.parse::<usize>().ok()).map(|mb| mb << 20);
    let dir = std::env::var("BENCH_DIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
    let path = std::path::Path::new(&dir).join("table_bench.qsql");
    let _ = std::fs::remove_file(&path);
    let schema = Schema { dim: 64, attrs: vec![("cat".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let options = || Options { memory_budget: budget, ..Options::default() };
    println!("rows {rows}, docs {docs}, budget {:?} MB, file {}", budget.map(|b| b >> 20), path.display());
    let mut x = 42u64;
    let run = |db: &Database, sql: &str, params: &[Value]| db.sql(sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
    {
        let db = Database::create_with(&path, schema.clone(), options()).unwrap();
        run(&db, "CREATE TABLE items (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, title TEXT, body TEXT)", &[]);
        let body = "內文".repeat(33);
        let t = Instant::now();
        for start in (0..rows).step_by(10_000) {
            db.begin().unwrap();
            for id in start..(start + 10_000).min(rows) {
                let r = rand(&mut x);
                db.sql(
                    "INSERT INTO items VALUES ($1, $2, $3, $4, $5)",
                    &[Value::Int(id as i64), Value::Text(format!("c{}", r % 100)), Value::Int((r >> 8) as i64 % 100), Value::Text(format!("標題 {id}")), Value::Text(body.clone())],
                )
                .unwrap();
            }
            db.commit().unwrap();
        }
        let s = t.elapsed().as_secs_f64();
        println!("insert, one statement per row, 10,000 rows per transaction: {s:.1} s ({:.0} rows/s)", rows as f64 / s);
        let t = Instant::now();
        run(&db, "CREATE INDEX items_cat ON items (cat, n)", &[]);
        println!("create index on (cat, n): {:.1} s", t.elapsed().as_secs_f64());
        let t = Instant::now();
        db.checkpoint().unwrap();
        println!("checkpoint: {:.1} s", t.elapsed().as_secs_f64());
        run(&db, "CREATE TABLE cats (name TEXT PRIMARY KEY, label TEXT)", &[]);
        db.begin().unwrap();
        for c in 0..100 {
            db.sql("INSERT INTO cats VALUES ($1, $2)", &[Value::Text(format!("c{c}")), Value::Text(format!("label {}", c % 10))]).unwrap();
        }
        db.commit().unwrap();

        // documents with a row each: one in ten in category 'x', one in a hundred owned by 7
        run(&db, "CREATE TABLE meta (doc TEXT PRIMARY KEY, cat TEXT, owner INTEGER)", &[]);
        let t = Instant::now();
        for start in (0..docs).step_by(2000) {
            db.begin().unwrap();
            for d in start..(start + 2000).min(docs) {
                let v: Vec<f32> = (0..64).map(|_| (rand(&mut x) % 2000) as f32 / 1000.0 - 1.0).collect();
                db.sql(&format!("PUT DOCUMENT 'd{d}' VERSION 1 TENANT 't' ATTRS (cat => {}) CHUNKS ((0, '文件 {d} 內容', $1))", d % 10), &[Value::Vector(v)]).unwrap();
                db.sql("INSERT INTO meta VALUES ($1, $2, $3)", &[Value::Text(format!("d{d}")), Value::Text(if d % 10 == 0 { "x".into() } else { format!("y{}", d % 7) }), Value::Int((d % 100) as i64)]).unwrap();
            }
            db.commit().unwrap();
        }
        println!("documents with a table row each: {:.1} s ({:.0} docs/s)", t.elapsed().as_secs_f64(), docs as f64 / t.elapsed().as_secs_f64());
        let t = Instant::now();
        drop(db);
        println!("close: {:.2} s; file {:.1} MB", t.elapsed().as_secs_f64(), std::fs::metadata(&path).unwrap().len() as f64 / 1e6);
    }
    let t = Instant::now();
    let db = Database::open_with(&path, options()).unwrap();
    println!("open: {:.3} s; resident {:.1} MB", t.elapsed().as_secs_f64(), db.status().storage.resident_bytes as f64 / 1e6);
    for pass in ["cold", "warm"] {
        let mut y = 7u64;
        let point = time(2000, |_| {
            let r = run(&db, "SELECT title FROM items WHERE id = $1", &[Value::Int((rand(&mut y) % rows as u64) as i64)]);
            assert_eq!(r.rows.len(), 1);
        });
        let index = time(300, |_| {
            let r = rand(&mut y);
            run(&db, "SELECT id, title FROM items WHERE cat = $1 AND n = $2", &[Value::Text(format!("c{}", r % 100)), Value::Int((r >> 8) as i64 % 100)]);
        });
        let range = time(300, |_| {
            let lo = (rand(&mut y) % rows as u64) as i64;
            run(&db, "SELECT id, n FROM items WHERE id >= $1 AND id < $2", &[Value::Int(lo), Value::Int(lo + 1000)]);
        });
        println!("{pass}: point lookup {point:.1} us, index lookup (about {} rows) {index:.0} us, key range of 1,000 rows {range:.0} us", rows / 10_000);
    }
    let scan = time(3, |_| {
        run(&db, "SELECT count(*), sum(n) FROM items WHERE n < 50", &[]);
    });
    let group = time(3, |_| {
        assert_eq!(run(&db, "SELECT cat, count(*), avg(n) FROM items GROUP BY cat", &[]).rows.len(), 100);
    });
    let join = time(3, |_| {
        assert_eq!(run(&db, "SELECT c.label, count(*) FROM items i JOIN cats c ON c.name = i.cat WHERE i.n < 10 GROUP BY c.label", &[]).rows.len(), 10);
    });
    let lookup_join = time(20, |_| {
        run(&db, "SELECT c.label, count(*) FROM cats c JOIN items i ON i.cat = c.name AND i.n = 3 WHERE c.label = 'label 4' GROUP BY c.label", &[]);
    });
    println!("full scan with a filter and two aggregates: {:.0} ms ({:.0} ns per row)", scan / 1e3, scan * 1e3 / rows as f64);
    println!("group by 100 categories over every row: {:.0} ms", group / 1e3);
    println!("hash join of 10% of the rows with a 100-row table, grouped: {:.0} ms", join / 1e3);
    println!("index join: 10 categories x their rows with n = 3 (about {} rows): {:.2} ms", rows / 1000, lookup_join / 1e3);

    // a retrieval, alone and restricted by a table
    let mut y = 99u64;
    let mut q = || Value::Vector((0..64).map(|_| (rand(&mut y) % 2000) as f32 / 1000.0 - 1.0).collect());
    let mut bench = |name: &str, sql: &str, n: usize| {
        let mut eligible = 0;
        let us = time(n, |_| {
            let r = run(&db, sql, &[q()]);
            eligible = r.eligible.unwrap_or(0);
        });
        println!("{name}: {:.2} ms (eligible {eligible})", us / 1e3);
    };
    bench("retrieve, dense exact k=10", "SELECT chunk_id, score FROM retrieve(mode => 'dense', vector => $1) FETCH FIRST 10 ROWS ONLY", 30);
    bench("  + attribute filter (10%)", "SELECT chunk_id, score FROM retrieve(mode => 'dense', vector => $1) WHERE cat = 0 FETCH FIRST 10 ROWS ONLY", 30);
    bench("  + LEFT JOIN meta (decorates 10 rows)", "SELECT r.chunk_id, m.cat FROM retrieve(mode => 'dense', vector => $1) r LEFT JOIN meta m ON m.doc = r.doc_id FETCH FIRST 10 ROWS ONLY", 30);
    bench("  + JOIN meta WHERE cat = 'x' (10% of the documents)", "SELECT r.chunk_id, m.cat FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' FETCH FIRST 10 ROWS ONLY", 10);
    bench("  + JOIN meta WHERE owner = 7 (1%)", "SELECT r.chunk_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.owner = 7 FETCH FIRST 10 ROWS ONLY", 10);
    bench("  + doc_id IN (SELECT ... WHERE owner = 70 AND cat = 'x') (1%)", "SELECT chunk_id FROM retrieve(mode => 'dense', vector => $1) WHERE doc_id IN (SELECT doc FROM meta WHERE owner = 70 AND cat = 'x') FETCH FIRST 10 ROWS ONLY", 10);
    bench("  + JOIN meta (every document has a row)", "SELECT r.chunk_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id FETCH FIRST 10 ROWS ONLY", 5);
    let t = Instant::now();
    run(&db, "CREATE INDEX meta_cat ON meta (cat); CREATE INDEX meta_owner ON meta (owner)", &[]);
    println!("two indexes on meta: {:.2} s", t.elapsed().as_secs_f64());
    bench("  indexed: JOIN meta WHERE cat = 'x' (10%)", "SELECT r.chunk_id, m.cat FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' FETCH FIRST 10 ROWS ONLY", 10);
    bench("  indexed: JOIN meta WHERE owner = 7 (1%)", "SELECT r.chunk_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.owner = 7 FETCH FIRST 10 ROWS ONLY", 10);
    bench("  indexed: JOIN meta WHERE owner = 7 AND cat LIKE 'y3' (0.14%)", "SELECT r.chunk_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.owner = 7 AND m.cat LIKE 'y3' FETCH FIRST 10 ROWS ONLY", 10);
    let st = db.status();
    println!("resident {:.1} MB (estimated {:.1}), pool {} of {} pages", st.storage.resident_bytes as f64 / 1e6, st.storage.estimated_resident_bytes as f64 / 1e6, st.storage.pool_pages, st.storage.pool_budget_pages);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

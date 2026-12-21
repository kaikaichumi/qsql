//! What sharing a file between processes costs: how long another process takes to apply a
//! commit it reads from the log (replay per frame), how long it takes to start again from a
//! newer checkpoint (a re-base costs about an open), and the statements of one process alone.
//!
//! BENCH_ROWS (default 20,000) commits of one row each, with and without a retrieval index
//! over the row's text; BENCH_DIR is where the files go; BENCH_PROCESSES=0 or 1 opens them
//! for one process or to be shared. Prints one line per measurement.

use std::time::Instant;

use qsql_core::{Database, Options, Schema, StatsScope, Value};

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

fn text(i: usize) -> String {
    let words = ["river", "stone", "lantern", "harbor", "meadow", "copper", "willow", "signal", "orchard", "ember", "glacier", "thimble"];
    (0..120).map(|k| words[(i * 7 + k * 13 + k * k) % words.len()]).collect::<Vec<_>>().join(" ")
}

/// A file opened for this process alone and one opened to be shared, side by side in one
/// process, measured in alternating rounds: what sharing costs one process that is alone.
fn compare(dir: &std::path::Path, rows: usize) {
    let open = |name: &str, processes: bool| {
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        let db = Database::create_with(&path, Schema { dim: 4, attrs: Vec::new(), analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, Options { processes: Some(processes), ..Options::default() }).unwrap();
        db.sql("CREATE TABLE items (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, body TEXT)", &[]).unwrap();
        db.begin().unwrap();
        for i in 0..rows {
            db.sql("INSERT INTO items VALUES ($1, $2, $3, $4)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 10)), Value::Int(i as i64 * 3), Value::Text(text(i))]).unwrap();
        }
        db.commit().unwrap();
        (db, path)
    };
    let (alone, a) = open("processes_bench_alone.qsql", false);
    let (shared, b) = open("processes_bench_shared.qsql", true);
    let mut m: [[Vec<f64>; 3]; 2] = Default::default();
    for round in 0..30 {
        for (k, db) in [&alone, &shared].into_iter().enumerate() {
            let k = if round % 2 == 0 { k } else { 1 - k };
            let db = if round % 2 == 0 { db } else if k == 0 { &alone } else { &shared };
            m[k][0].push(time(2_000, |i| {
                db.sql("SELECT body FROM items WHERE id = $1", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
            }));
            m[k][1].push(time(2_000, |i| {
                db.sql("BEGIN; SELECT n FROM items WHERE id = $1; COMMIT", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
            }));
            m[k][2].push(time(50, |i| {
                db.sql("UPDATE items SET n = n + 1 WHERE id = $1", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
            }));
        }
    }
    for (k, name) in ["alone", "shared"].iter().enumerate() {
        let [q, t, u] = m[k].clone();
        println!("{name}: point query {:.2} us, BEGIN; SELECT; COMMIT {:.2} us, one-row UPDATE {:.1} us (median of 30 rounds of p50s)", p50(q), p50(t), p50(u));
    }
    drop((alone, shared));
    let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
}

fn main() {
    let rows = env("BENCH_ROWS", 20_000);
    if std::env::var("BENCH_COMPARE").is_ok() {
        let dir = std::env::var("BENCH_DIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
        compare(std::path::Path::new(&dir), rows);
        return;
    }
    let dir = std::env::var("BENCH_DIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
    let dir = std::path::Path::new(&dir);
    for (name, index) in [("rows", false), ("passages", true)] {
        let path = dir.join(format!("processes_bench_{name}.qsql"));
        let copy = dir.join(format!("processes_bench_{name}_log.qsql"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&copy);
        // BENCH_PROCESSES=0 opens the files for this process alone, =1 to be shared
        let processes = std::env::var("BENCH_PROCESSES").ok().map(|v| v == "1");
        let options = || Options { checkpoint_bytes: Some(u64::MAX), processes, ..Options::default() };
        {
            let db = Database::create_with(&path, Schema { dim: 4, attrs: Vec::new(), analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, options()).unwrap();
            db.sql("CREATE TABLE items (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, body TEXT)", &[]).unwrap();
            if index {
                db.sql("CREATE RETRIEVAL INDEX items_ri ON items (body)", &[]).unwrap();
            }
            db.checkpoint().unwrap();
            let t = Instant::now();
            for i in 0..rows {
                db.sql("INSERT INTO items VALUES ($1, $2, $3, $4)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 10)), Value::Int(i as i64 * 3), Value::Text(text(i))]).unwrap();
            }
            let secs = t.elapsed().as_secs_f64();
            println!("{name}: {rows} commits of one row in {secs:.2} s ({:.1} us a commit)", secs * 1e6 / rows as f64);
            // the file with its log, as a process that died now would leave it
            let mut out = std::fs::File::create(&copy).unwrap();
            db.backup(&mut out).unwrap();
        }
        // the copy replays every commit as it opens; the original was checkpointed at close
        let t = Instant::now();
        let replayed = Database::open_with(&copy, options()).unwrap();
        let with_log = t.elapsed().as_secs_f64();
        drop(replayed);
        let t = Instant::now();
        let db = Database::open_with(&path, options()).unwrap();
        let checkpointed = t.elapsed().as_secs_f64();
        println!("{name}: open with {rows} frames of log {:.1} ms, from a checkpoint {:.1} ms: {:.1} us a frame to apply, a re-base costs about {:.1} ms", with_log * 1e3, checkpointed * 1e3, (with_log - checkpointed) * 1e6 / rows as f64, checkpointed * 1e3);
        let point = time(20_000, |i| {
            db.sql("SELECT body FROM items WHERE id = $1", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
        });
        let txn = time(20_000, |i| {
            db.sql("BEGIN; SELECT n FROM items WHERE id = $1; COMMIT", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
        });
        let write = time(2_000, |i| {
            db.sql("UPDATE items SET n = n + 1 WHERE id = $1", &[Value::Int((i * 7919 % rows) as i64)]).unwrap();
        });
        println!("{name}: point query {point:.2} us, BEGIN; SELECT; COMMIT {txn:.2} us, one-row UPDATE {write:.1} us (p50)");
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&copy);
    }
}

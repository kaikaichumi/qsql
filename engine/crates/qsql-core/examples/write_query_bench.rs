//! Text queries while the index is being written (E12): what a query costs when its terms
//! changed since the last checkpoint.
//!
//!     cargo run --release -p qsql-core --example write_query_bench
//!
//! BENCH_CORPUS (required): a JSONL file of passages ({"title", "text"} per line).
//! BENCH_QUERIES (required): one of questions ({"text"}).
//! BENCH_ROWS (default: every passage), BENCH_BUDGET_MB (none), BENCH_DIR,
//! BENCH_BATCH (rows per commit while querying, default 20), BENCH_ROUNDS (default 600),
//! BENCH_BULK (rows of the bulk write, default 20000), BENCH_ASKED (questions, default 50),
//! BENCH_HOLD (hold the corpus in memory besides: the engine's budget counts the whole heap).

use std::time::Instant;

use qsql_core::*;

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

/// The passages of a JSONL file one after the other, never more than a commit's worth in
/// memory: the engine counts the whole heap of the process against its memory budget, so a
/// corpus held here would leave its page pool next to nothing (the first version of this
/// program did, and measured a pool of 8 MB).
struct Passages(std::io::Lines<std::io::BufReader<std::fs::File>>);

impl Passages {
    fn open(path: &str) -> Self {
        use std::io::BufRead;
        Passages(std::io::BufReader::new(std::fs::File::open(path).unwrap_or_else(|e| panic!("{path}: {e}"))).lines())
    }
}

impl Iterator for Passages {
    type Item = (String, String);

    fn next(&mut self) -> Option<(String, String)> {
        let v: serde_json::Value = serde_json::from_str(&self.0.next()?.unwrap()).unwrap();
        Some((v["title"].as_str().unwrap_or("").to_string(), v["text"].as_str().unwrap_or("").to_string()))
    }
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// (median, 95th percentile)
fn spread(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[(v.len() * 95 / 100).min(v.len() - 1)])
}

fn main() {
    let corpus = std::env::var("BENCH_CORPUS").expect("BENCH_CORPUS");
    let n = Passages::open(&corpus).0.count().min(env("BENCH_ROWS", usize::MAX));
    let rows = std::cell::RefCell::new(Passages::open(&corpus));
    // BENCH_HOLD: keep the corpus in memory all the same, as a host with that much of its own
    // on the heap (and as the first version of this program did, for comparing with it)
    let _held = std::env::var("BENCH_HOLD").is_ok().then(|| read_jsonl(&corpus, n));
    let questions: Vec<String> = read_jsonl(&std::env::var("BENCH_QUERIES").expect("BENCH_QUERIES"), env("BENCH_ASKED", 50)).into_iter().map(|q| q.1).collect();
    let budget = std::env::var("BENCH_BUDGET_MB").ok().and_then(|v| v.parse::<usize>().ok()).map(|mb| mb << 20);
    let (batch, rounds, bulk) = (env("BENCH_BATCH", 20), env("BENCH_ROUNDS", 600), env("BENCH_BULK", 20_000));
    let first = n.checked_sub(batch * rounds + bulk).expect("more rows than the writes need");
    let dir = std::env::var("BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("qsql-write-query-bench"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("wq.qsql");
    let _ = std::fs::remove_file(&path);
    println!("rows {n} ({first} before the measurements), budget {:?} MB, {} questions, commits of {batch} rows", budget.map(|b| b >> 20), questions.len());

    let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let db = Database::create_with(&path, schema, Options { memory_budget: budget, manual_embedding: true, ..Options::default() }).unwrap();
    db.sql("CREATE TABLE articles (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT NOT NULL)", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX ri ON articles (title, body) FILTER (dept)", &[]).unwrap();
    let write = |from: usize, to: usize, per_commit: usize| -> Vec<f64> {
        let mut times = Vec::new();
        for start in (from..to).step_by(per_commit) {
            // the rows come in the file's order; reading them is not part of the commit
            let end = (start + per_commit).min(to);
            let batch: Vec<(String, String)> = rows.borrow_mut().by_ref().take(end - start).collect();
            let t = Instant::now();
            db.sql("BEGIN", &[]).unwrap();
            for (i, (title, text)) in (start..end).zip(batch) {
                db.sql("INSERT INTO articles VALUES ($1, $2, $3, $4)", &[Value::Int(i as i64), Value::Text(title), Value::Text(text), Value::Text(format!("d{}", i % 10))]).unwrap();
            }
            db.sql("COMMIT", &[]).unwrap();
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        times
    };
    let ask = |i: usize| -> f64 {
        let t = Instant::now();
        db.sql("SELECT id FROM retrieve(ri, mode => 'lexical', text => $1) LIMIT 10", &[Value::Text(questions[i % questions.len()].clone())]).unwrap();
        t.elapsed().as_secs_f64() * 1e3
    };
    // with `--features prof`, also where the queries' time went (per query)
    let passes = |k: usize| -> Vec<f64> {
        prof::reset();
        let times = (0..k * questions.len()).map(&ask).collect();
        print!("{}", prof::report(k * questions.len()));
        times
    };
    let show = |name: &str, times: Vec<f64>| {
        let (p50, p95) = spread(times);
        println!("  {name}: p50 {p50:.2} ms, p95 {p95:.2} ms");
    };

    let t = Instant::now();
    write(0, first, 5000);
    db.checkpoint().unwrap();
    println!("loaded in {:.1} s; file {} MB", t.elapsed().as_secs_f64(), std::fs::metadata(&path).unwrap().len() >> 20);

    println!("\ntext queries, k = 10:");
    passes(1);
    let s0 = db.status().storage;
    show("nothing written since the checkpoint", passes(5));
    let s1 = db.status().storage;
    if budget.is_some() {
        println!("    page pool {} MB; {:.1} pages read from the file a query; resident {} MB, of it {} MB only a checkpoint frees", s1.pool_pages * 16384 >> 20, (s1.pool_misses - s0.pool_misses) as f64 / (5 * questions.len()) as f64, s1.resident_bytes >> 20, s1.dirty_bytes >> 20);
    }

    // one commit, one query, and so on: every query finds terms the commit before it changed
    let mut asked = Vec::new();
    let mut commits = Vec::new();
    let before = db.status().storage;
    let mut query_misses = 0;
    prof::reset();
    let t = Instant::now();
    for r in 0..rounds {
        let at = first + r * batch;
        commits.extend(write(at, at + batch, batch));
        // (the status is not free: only where its numbers mean something)
        let m = if budget.is_some() { db.status().storage.pool_misses } else { 0 };
        asked.push(ask(r));
        if budget.is_some() {
            query_misses += db.status().storage.pool_misses - m;
        }
    }
    let took = t.elapsed().as_secs_f64();
    show(&format!("one query after every commit of {batch} rows ({rounds} rounds)"), asked);
    let (c50, c95) = spread(commits);
    println!("    the commits: p50 {c50:.2} ms, p95 {c95:.2} ms; {:.0} rows a second with the queries between them", (rounds * batch) as f64 / took);
    // with `--features prof`: where the commits' time went, per row
    print!("{}", prof::report(rounds * batch));
    let after = db.status().storage;
    println!("    {} checkpoints in those rounds; the file grew by {} MB", after.checkpoints - before.checkpoints, (after.pages as i64 - before.pages as i64) * 16384 / (1 << 20));
    let misses = after.pool_misses - before.pool_misses;
    if budget.is_some() {
        println!("    page pool {} MB; {:.1} pages read from the file a query, {:.1} a commit; resident {} MB, of it {} MB only a checkpoint frees", after.pool_pages * 16384 >> 20, query_misses as f64 / rounds as f64, (misses - query_misses) as f64 / rounds as f64, after.resident_bytes >> 20, after.dirty_bytes >> 20);
    }

    show("after those writes, nothing written since", passes(3));

    let at = first + rounds * batch;
    let t = Instant::now();
    write(at, at + bulk, 5000);
    println!("  ({bulk} rows more in commits of 5000: {:.1} s)", t.elapsed().as_secs_f64());
    show("after a bulk write, first time each question is asked", passes(1));
    show("after a bulk write, asked again", passes(3));

    let t = Instant::now();
    db.checkpoint().unwrap();
    println!("  (checkpoint: {:.2} s)", t.elapsed().as_secs_f64());
    show("after the checkpoint, first time each question is asked", passes(1));
    show("after the checkpoint, asked again", passes(3));
    std::thread::sleep(std::time::Duration::from_secs(3));
    show("three seconds later", passes(3));
    println!("resident {} MB; file {} MB", db.status().storage.resident_bytes >> 20, std::fs::metadata(&path).unwrap().len() >> 20);
}

//! Retrieval indexes over a table (E8): what deriving the index costs each write, and what
//! conditions on the table's columns cost each search.
//!
//!     cargo run --release -p qsql-core --example retrieval_bench
//!
//! BENCH_ROWS (default 200000), BENCH_DIM (128), BENCH_BUDGET_MB (none), BENCH_DIR.
//! BENCH_CORPUS: a JSONL file of passages ({"title", "text"} per line) to use as the rows'
//! text, and BENCH_QUERIES: one of questions ({"text"}); without them the text is synthetic
//! (two-character words with a long-tailed frequency), which is cruder than real text.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use qsql_core::*;

/// Words of the synthetic language: two CJK characters each.
const VOCABULARY: usize = 20_000;

fn word(i: usize) -> String {
    let c = |k: usize| char::from_u32(0x4E00 + (k % 3000) as u32).unwrap();
    [c(i * 7 + 13), c(i * 31 + i / 3000 * 17 + 5)].iter().collect()
}

/// A word with a long-tailed frequency: a few words are in most rows, most words in few.
fn frequent(x: &mut u64) -> usize {
    let u = (rand(x) % 1_000_000) as f64 / 1_000_000.0;
    (VOCABULARY as f64 * u.powi(3)) as usize
}

fn rand(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (*x ^ (*x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn read_jsonl(path: &str, field: &str, limit: usize) -> Vec<(String, String)> {
    use std::io::BufRead;
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap_or_else(|e| panic!("{path}: {e}")));
    let mut out = Vec::new();
    for line in file.lines() {
        let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        out.push((v["title"].as_str().unwrap_or("").to_string(), v[field].as_str().unwrap_or("").to_string()));
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// The passages, kept where the engine does not count them. The engine holds every byte the
/// process allocates through Rust's allocator against its memory budget, so a corpus in
/// ordinary strings (as this program held it until E12) left the engine what the budget had
/// over after the benchmark's own data: of "256 MB", about 150. The objects of a Python host
/// are not counted that way; neither is this.
struct Passages {
    bytes: *mut u8,
    layout: std::alloc::Layout,
    /// Where each passage's title and text end.
    ends: Vec<(usize, usize)>,
}

impl Passages {
    fn new(rows: Vec<(String, String)>) -> Self {
        use std::alloc::GlobalAlloc;
        let total = rows.iter().map(|r| r.0.len() + r.1.len()).sum::<usize>().max(1);
        let layout = std::alloc::Layout::array::<u8>(total).unwrap();
        // SAFETY: a plain byte buffer of non-zero size, straight from the system allocator
        // (past the engine's counting one); freed with the same layout in `drop`
        let bytes = unsafe { std::alloc::System.alloc(layout) };
        assert!(!bytes.is_null(), "{total} bytes for the corpus");
        let (mut at, mut ends) = (0, Vec::with_capacity(rows.len()));
        for (title, text) in &rows {
            let mut put = |s: &str| {
                // SAFETY: the buffer holds the sum of every length, and `at` is the sum so far
                unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), bytes.add(at), s.len()) };
                at += s.len();
                at
            };
            ends.push((put(title), put(text)));
        }
        Passages { bytes, layout, ends }
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// (title, text) of passage `i`.
    fn get(&self, i: usize) -> Option<(&str, &str)> {
        let &(title, text) = self.ends.get(i)?;
        let start = if i == 0 { 0 } else { self.ends[i - 1].1 };
        // SAFETY: the buffer is `layout.size()` initialized bytes, and each range is a whole string copied in by `new`
        let all = unsafe { std::slice::from_raw_parts(self.bytes, self.layout.size()) };
        unsafe { Some((std::str::from_utf8_unchecked(&all[start..title]), std::str::from_utf8_unchecked(&all[title..text]))) }
    }
}

impl Drop for Passages {
    fn drop(&mut self) {
        use std::alloc::GlobalAlloc;
        // SAFETY: allocated in `new` with this layout
        unsafe { std::alloc::System.dealloc(self.bytes, self.layout) }
    }
}

/// About 200 characters in sentences.
fn body(i: usize, x: &mut u64) -> String {
    let mut s = format!("編號{i:07}的文件。");
    for _ in 0..12 {
        for _ in 0..7 {
            s.push_str(&word(frequent(x)));
        }
        s.push('。');
    }
    s
}

fn vector(dim: usize, x: &mut u64) -> Vec<f32> {
    let v: Vec<f32> = (0..dim).map(|_| (rand(x) % 2001) as f32 / 1000.0 - 1.0).collect();
    let n = v.iter().map(|a| a * a).sum::<f32>().sqrt();
    v.iter().map(|a| a / n).collect()
}

/// A model that costs nothing but (optionally) time: `delay` per call, as a model server would.
struct Model {
    dim: usize,
    delay: Duration,
    calls: AtomicUsize,
}

impl Embedder for Model {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[String], _query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        self.calls.fetch_add(1, SeqCst);
        std::thread::sleep(self.delay);
        Ok(texts
            .iter()
            .map(|t| {
                let mut x = t.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
                vector(self.dim, &mut x)
            })
            .collect())
    }
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let (n, dim) = (env("BENCH_ROWS", 200_000), env("BENCH_DIM", 128));
    let budget = std::env::var("BENCH_BUDGET_MB").ok().and_then(|v| v.parse::<usize>().ok()).map(|mb| mb << 20);
    let dir = std::env::var("BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("qsql-retrieval-bench"));
    std::fs::create_dir_all(&dir).unwrap();
    let options = || Options { memory_budget: budget, manual_embedding: true, ..Options::default() };
    let schema = || Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    // the rows' text: real passages when given, else synthetic
    let corpus = Passages::new(std::env::var("BENCH_CORPUS").map(|p| read_jsonl(&p, "text", n)).unwrap_or_default());
    let questions: Vec<String> = std::env::var("BENCH_QUERIES").map(|p| read_jsonl(&p, "text", 2000).into_iter().map(|q| q.1).collect()).unwrap_or_default();
    let n = if corpus.is_empty() { n } else { n.min(corpus.len()) };
    let chars = if corpus.is_empty() { 0 } else { (0..corpus.len()).map(|i| corpus.get(i).unwrap().1.chars().count()).sum::<usize>() / corpus.len() };
    println!("rows {n}, dim {dim}, budget {:?} MB, text: {}", budget.map(|b| b >> 20), if corpus.is_empty() { "synthetic".to_string() } else { format!("real passages, {chars} characters on average") });
    // the engine counts the whole process's heap as resident: what this program holds itself
    let held: usize = corpus.ends.capacity() * 16 + questions.iter().map(|q| q.capacity() + 24).sum::<usize>();
    let text_of = |i: usize, x: &mut u64| -> (String, String) {
        match corpus.get(i) {
            Some((title, text)) => (title.to_string(), text.to_string()),
            None => (format!("標題 {i}"), body(i, x)),
        }
    };
    let table = format!("CREATE TABLE articles (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT NOT NULL, year INTEGER NOT NULL, price REAL, author INTEGER, emb VECTOR({dim}))");
    let load = |db: &Database, from: usize, to: usize, vectors: bool| {
        let mut x = 7u64 + from as u64;
        for start in (from..to).step_by(5000) {
            db.sql("BEGIN", &[]).unwrap();
            for i in start..(start + 5000).min(to) {
                let emb = if vectors { Value::Vector(vector(dim, &mut x)) } else { Value::Null };
                let (title, text) = text_of(i, &mut x);
                let row = [Value::Int(i as i64), Value::Text(title), Value::Text(text), Value::Text(format!("d{}", i % 10)), Value::Int(2000 + (i % 25) as i64), Value::Float((i % 1000) as f64), Value::Int((i % 500) as i64), emb];
                db.sql("INSERT INTO articles VALUES ($1, $2, $3, $4, $5, $6, $7, $8)", &row).unwrap();
            }
            db.sql("COMMIT", &[]).unwrap();
        }
    };

    // ---- what the index costs a write ----
    let small = n.min(50_000);
    println!("\nwrites ({small} rows, 5,000 per transaction; rows per second):");
    let cases: [(&str, &str, bool); 5] = [
        ("the table alone", "", false),
        ("+ lexical index (one chunk per row)", "CREATE RETRIEVAL INDEX ri ON articles (title, body) FILTER (dept, year)", false),
        ("+ lexical index, chunks of 120 characters", "CREATE RETRIEVAL INDEX ri ON articles (title, body) CHUNK 120 OVERLAP 20 FILTER (dept, year)", false),
        ("+ index with the row's own vector", "CREATE RETRIEVAL INDEX ri ON articles (title, body) VECTOR emb FILTER (dept, year)", true),
        ("+ index embedded by a model in the commit (free model)", "CREATE RETRIEVAL INDEX ri ON articles (title, body) EMBED WITH 'free' FILTER (dept, year)", false),
    ];
    for (name, index, vectors) in cases {
        let path = dir.join("writes.qsql");
        let _ = std::fs::remove_file(&path);
        let db = Database::create_with(&path, schema(), options()).unwrap();
        let free = Arc::new(Model { dim, delay: Duration::ZERO, calls: AtomicUsize::new(0) });
        db.register_embedder("free", free.clone());
        db.sql(&table, &[]).unwrap();
        if !index.is_empty() {
            db.sql(index, &[]).unwrap();
        }
        let t = Instant::now();
        load(&db, 0, small, vectors);
        let s = t.elapsed().as_secs_f64();
        let chunks = db.retrieval_status().first().map_or(0, |r| r.chunks);
        println!("  {name}: {:.0} rows/s ({chunks} chunks, {} model calls)", small as f64 / s, free.calls.load(SeqCst));
    }
    // a model that takes 20 ms per call: in the commit, and after it
    for (name, clause) in [("in the commit", ""), ("after the commit (ASYNC)", " ASYNC")] {
        let path = dir.join("writes.qsql");
        let _ = std::fs::remove_file(&path);
        let db = Database::create_with(&path, schema(), options()).unwrap();
        let slow = Arc::new(Model { dim, delay: Duration::from_millis(20), calls: AtomicUsize::new(0) });
        db.register_embedder("slow", slow.clone());
        db.sql(&table, &[]).unwrap();
        db.sql(&format!("CREATE RETRIEVAL INDEX ri ON articles (title, body) EMBED WITH 'slow'{clause}"), &[]).unwrap();
        let rows = 5000;
        let t = Instant::now();
        load(&db, 0, rows, false);
        let commit = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let p = db.embed_pending().unwrap();
        println!("  a model taking 20 ms per call of 64 texts, {name}: {rows} rows committed in {commit:.2} s; caught up {:.2} s later ({} embedded, {} calls)", t.elapsed().as_secs_f64(), p.embedded, slow.calls.load(SeqCst));
    }

    // ---- the full table: an index created over existing rows, then searches ----
    let path = dir.join("search.qsql");
    let _ = std::fs::remove_file(&path);
    let db = Database::create_with(&path, schema(), options()).unwrap();
    db.sql(&table, &[]).unwrap();
    db.sql("CREATE TABLE authors (id INTEGER PRIMARY KEY, country TEXT); CREATE INDEX authors_country ON authors (country); CREATE INDEX articles_author ON articles (author)", &[]).unwrap();
    db.sql("BEGIN", &[]).unwrap();
    for a in 0..500 {
        db.sql("INSERT INTO authors VALUES ($1, $2)", &[Value::Int(a), Value::Text(format!("c{}", a % 10))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    let t = Instant::now();
    load(&db, 0, n, true);
    println!("\n{n} rows loaded in {:.1} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    db.sql("CREATE RETRIEVAL INDEX ri ON articles (title, body) VECTOR emb FILTER (dept, year)", &[]).unwrap();
    println!("CREATE RETRIEVAL INDEX over them: {:.1} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    db.checkpoint().unwrap();
    println!("checkpoint: {:.1} s; file {} MB", t.elapsed().as_secs_f64(), std::fs::metadata(&path).unwrap().len() >> 20);
    print!("{}", db.storage_report());
    drop(db);
    let t = Instant::now();
    let db = Database::open_with(&path, options()).unwrap();
    println!("open: {:.3} s; resident {} MB", t.elapsed().as_secs_f64(), db.status().storage.resident_bytes.saturating_sub(held) >> 20);

    // every case answers the same 41 questions: two words of middling frequency and a vector
    let timed = |name: &str, sql: &str, with_vector: bool| {
        let mut x = 99u64;
        let mut times = Vec::new();
        let mut eligible = 0;
        let mut rows = 0;
        for _ in 0..41 {
            let words = match questions.is_empty() {
                true => format!("{} {}", word(50 + (rand(&mut x) % 2000) as usize), word(50 + (rand(&mut x) % 2000) as usize)),
                false => questions[(rand(&mut x) % questions.len() as u64) as usize].clone(),
            };
            let v = vector(dim, &mut x);
            let mut params = vec![Value::Text(words)];
            if with_vector {
                params.push(Value::Vector(v));
            }
            let t = Instant::now();
            let out = db.sql(sql, &params).unwrap().pop().unwrap();
            times.push(t.elapsed().as_secs_f64() * 1e3);
            eligible = out.eligible.unwrap_or(0);
            rows = out.rows.len();
        }
        println!("  {name}: {:.2} ms ({eligible} eligible, {rows} rows)", median(times));
    };
    println!("\nsearches (median of 41, k = 10):");
    timed("(warm-up)", "SELECT doc_id FROM retrieve(ri, text => $1, vector => $2) LIMIT 10", true);
    timed("text, ids only", "SELECT doc_id FROM retrieve(ri, text => $1) LIMIT 10", false);
    timed("text, the row's columns", "SELECT id, title, year, price FROM retrieve(ri, text => $1) LIMIT 10", false);
    timed("text + vector (hybrid)", "SELECT id, score FROM retrieve(ri, text => $1, vector => $2) LIMIT 10", true);
    timed("vector alone", "SELECT id, score FROM retrieve(ri, vector => $2) LIMIT 10", true);
    timed("FILTER column, 10% (dept = 'd3')", "SELECT id FROM retrieve(ri, text => $1) WHERE dept = 'd3' LIMIT 10", false);
    timed("FILTER columns, 0.4% (dept and year)", "SELECT id FROM retrieve(ri, text => $1) WHERE dept = 'd3' AND year = 2003 LIMIT 10", false);
    timed("other column, 10% (price < 100): the table is read whole", "SELECT id FROM retrieve(ri, text => $1) WHERE price < 100 LIMIT 10", false);
    timed("primary key range, 1% (id < n/100)", &format!("SELECT id FROM retrieve(ri, text => $1) WHERE id < {} LIMIT 10", n / 100), false);
    timed("indexed column, 0.2% (author = 7)", "SELECT id FROM retrieve(ri, text => $1) WHERE author = 7 LIMIT 10", false);
    timed("join through an indexed column, 0.2% (the authors named 3)", "SELECT r.id FROM retrieve(ri, text => $1) r JOIN authors a ON a.id = r.author WHERE a.id = 3 LIMIT 10", false);
    timed("join through an indexed column, 10% (authors of one country)", "SELECT r.id FROM retrieve(ri, text => $1) r JOIN authors a ON a.id = r.author WHERE a.country = 'c3' LIMIT 10", false);
    timed("hybrid + FILTER 10% + the row's columns", "SELECT id, title, score FROM retrieve(ri, text => $1, vector => $2) WHERE dept = 'd3' LIMIT 10", true);
    let st = db.status();
    println!("resident after the searches: {} MB, page pool {} MB", st.storage.resident_bytes.saturating_sub(held) >> 20, (st.storage.pool_pages * 16) >> 10);

    // ---- updates: what must be derived again ----
    println!("\nupdates of 2,000 rows in one transaction:");
    for (name, sql) in [
        ("a column the index does not read (price)", "UPDATE articles SET price = price + 1 WHERE id < 2000"),
        ("a FILTER column (year): changed in place", "UPDATE articles SET year = year + 1 WHERE id < 2000"),
        ("the text (body)", "UPDATE articles SET body = body || '補充說明。' WHERE id < 2000"),
    ] {
        let t = Instant::now();
        db.sql(sql, &[]).unwrap();
        println!("  {name}: {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    }
    // ---- a new generation (E11): another chunking and a model, built while the old answers ----
    println!("\na new generation (chunks of 120 characters, embedded by a model that costs no time):");
    let free = Arc::new(Model { dim, delay: Duration::ZERO, calls: AtomicUsize::new(0) });
    db.register_embedder("free", free.clone());
    let mut next = n + 1_000_000;
    let mut write = |rows: usize| -> f64 {
        let t = Instant::now();
        load(&db, next, next + rows, true);
        next += rows;
        rows as f64 / t.elapsed().as_secs_f64()
    };
    // the same 41 questions as above, over and over: `x` counts them
    let asked: Vec<String> = {
        let mut seed = 99u64;
        (0..41)
            .map(|_| {
                let words = match questions.is_empty() {
                    true => format!("{} {}", word(50 + (rand(&mut seed) % 2000) as usize), word(50 + (rand(&mut seed) % 2000) as usize)),
                    false => questions[(rand(&mut seed) % questions.len() as u64) as usize].clone(),
                };
                vector(dim, &mut seed);
                words
            })
            .collect()
    };
    let ask = |x: &mut u64| -> f64 {
        *x += 1;
        let words = asked[(*x % 41) as usize].clone();
        let t = Instant::now();
        db.sql("SELECT id FROM retrieve(ri, mode => 'lexical', text => $1) LIMIT 10", &[Value::Text(words)]).unwrap();
        t.elapsed().as_secs_f64() * 1e3
    };
    // every measurement of writes starts from a checkpoint, so none carries the last one's
    db.checkpoint().unwrap();
    println!("  writes with one generation: {:.0} rows/s", write(5000));
    let t = Instant::now();
    db.sql("ALTER RETRIEVAL INDEX ri REBUILD CHUNK 120 OVERLAP 20 EMBED WITH 'free'", &[]).unwrap();
    println!("  ALTER RETRIEVAL INDEX ... REBUILD: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    let t = Instant::now();
    let (mut steps, mut during, mut x, mut wrote) = (0usize, Vec::new(), 5u64, None);
    loop {
        let p = db.embed_step().unwrap();
        steps += 1;
        if steps % 100 == 0 {
            during.push(ask(&mut x));
        }
        let building = db.retrieval_status().into_iter().find(|s| s.generation == 2).unwrap();
        if wrote.is_none() && building.rows_done * 2 >= building.rows_total {
            wrote = Some(write(5000));
        }
        if p.filled + p.embedded + p.failed == 0 {
            break;
        }
    }
    let built = db.retrieval_status().into_iter().find(|s| s.generation == 2).unwrap();
    println!(
        "  built in {:.1} s ({steps} steps; {} rows, {} chunks, {} model calls); a text query on the old generation meanwhile: {:.2} ms; writes half way: {:.0} rows/s",
        t.elapsed().as_secs_f64(),
        built.rows_done,
        built.chunks,
        built.model_calls,
        median(during),
        wrote.unwrap_or(0.0)
    );
    assert_eq!(built.role, "ready", "{built:?}");
    for statement in ["SWITCH", "ROLLBACK", "SWITCH"] {
        let t = Instant::now();
        db.sql(&format!("ALTER RETRIEVAL INDEX ri {statement}"), &[]).unwrap();
        println!("  {statement}: {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
    }
    // the first time a question is asked here, its terms are decoded (without a budget, whole)
    println!("  a text query on the new generation, right after the build: {:.2} ms the first time each question is asked", median((0..41).map(|_| ask(&mut x)).collect()));
    println!("  the same questions again, still before any checkpoint: {:.2} ms", median((0..82).map(|_| ask(&mut x)).collect()));
    let t = Instant::now();
    db.checkpoint().unwrap();
    println!("  checkpoint after the build: {:.1} s; file {} MB", t.elapsed().as_secs_f64(), std::fs::metadata(&path).unwrap().len() >> 20);
    (0..41).for_each(|_| {
        ask(&mut x);
    });
    println!("  a text query on the new generation, after the checkpoint: {:.2} ms", median((0..41).map(|_| ask(&mut x)).collect()));
    // the new generation has a model: a query that gives only its text is a hybrid one there
    let hybrid: Vec<f64> = (0..82)
        .map(|i| {
            let t = Instant::now();
            db.sql("SELECT id FROM retrieve(ri, text => $1) LIMIT 10", &[Value::Text(asked[i % 41].clone())]).unwrap();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    println!("  the same questions as hybrid queries (their text embedded by the model, an exact scan of {} vectors): {:.2} ms", built.chunks, median(hybrid[41..].to_vec()));
    println!("  writes with two generations (the new one answers, the old one is kept): {:.0} rows/s", write(5000));
    db.embed_pending().unwrap();
    db.sql("ALTER RETRIEVAL INDEX ri DROP GENERATION 1", &[]).unwrap();
    db.checkpoint().unwrap();
    println!("  writes after DROP GENERATION 1: {:.0} rows/s; file {} MB", write(5000), std::fs::metadata(&path).unwrap().len() >> 20);
    db.check().unwrap();
}

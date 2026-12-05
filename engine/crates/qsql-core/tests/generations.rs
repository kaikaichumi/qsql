//! Generations of a retrieval index (milestone E11, spec AT-4): `ALTER RETRIEVAL INDEX ...
//! REBUILD` starts a new generation with another model, chunking or analyzer; it is filled in
//! the background while the old one answers and both receive every write; `SWITCH` and
//! `ROLLBACK` are one commit each and lose nothing.

use std::sync::Arc;

use qsql_core::*;

const DIM: usize = 16;

/// Two models of the same dimension that place the same text differently.
struct Toy(usize);

impl Embedder for Toy {
    fn dim(&self) -> usize {
        DIM
    }

    fn embed(&self, texts: &[String], _query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0f32; DIM];
                let chars: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
                for w in chars.windows(2) {
                    v[(w[0] as usize * self.0 + w[1] as usize) % DIM] += 1.0;
                }
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
                v.iter().map(|x| x / norm).collect()
            })
            .collect())
    }
}

fn open(path: &std::path::Path, create: bool, manual: bool) -> Database {
    let options = Options { manual_embedding: manual, ..Options::default() };
    let db = if create {
        Database::create_with(path, Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, options).unwrap()
    } else {
        Database::open_with(path, options).unwrap()
    };
    db.register_embedder("a", Arc::new(Toy(31)));
    db.register_embedder("b", Arc::new(Toy(7)));
    db
}

fn rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    match db.sql(sql, &[]) {
        Ok(mut r) => r.pop().unwrap().rows,
        Err(e) => panic!("{sql}: {e}"),
    }
}

fn fails(db: &Database, sql: &str) -> String {
    match db.sql(sql, &[]) {
        Ok(_) => panic!("{sql} should fail"),
        Err(e) => e.to_string(),
    }
}

const WORDS: [&str; 12] = ["颱風", "停班停課", "所得稅", "申報", "期限", "公告", "補課", "安排", "規定", "標準", "延長", "說明"];

fn body(i: usize, salt: usize) -> String {
    // a few sentences, so a chunk size of 30 characters cuts most rows in two or three
    (0..5).map(|j| format!("第{i}則{}與{}的{}。", WORDS[(i + j + salt) % 12], WORDS[(i * 7 + j * 3 + salt) % 12], WORDS[(i / 3 + j * 5) % 12])).collect()
}

fn setup(db: &Database, index: &str) {
    db.sql("CREATE TABLE articles (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT)", &[]).unwrap();
    db.sql(index, &[]).unwrap();
}

/// The same writes for every database of a test: `step` picks rows before and after the
/// filling mark to rewrite, re-file, delete and add.
fn write(dbs: &[&Database], step: usize, n: usize) {
    for db in dbs {
        db.sql("BEGIN", &[]).unwrap();
        for k in 0..3 {
            let id = (step * 37 + k * 211) % n;
            db.sql("UPDATE articles SET body = $2 WHERE id = $1", &[Value::Int(id as i64), Value::Text(body(id, step + 1))]).unwrap();
            db.sql("UPDATE articles SET cat = $2 WHERE id = $1", &[Value::Int(((id + 5) % n) as i64), Value::Text(format!("c{}", step % 4))]).unwrap();
            db.sql("DELETE FROM articles WHERE id = $1", &[Value::Int(((id + 11) % n) as i64)]).unwrap();
        }
        let new = n + step;
        db.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(new as i64), Value::Text(format!("c{}", new % 4)), Value::Text(body(new, 0))]).unwrap();
        db.sql("COMMIT", &[]).unwrap();
    }
}

const QUERIES: [&str; 4] = [
    "SELECT id, score, generation FROM retrieve(ri{G}, text => '颱風 停班停課 的 標準') LIMIT 20",
    "SELECT id, score, generation FROM retrieve(ri{G}, text => '所得稅 申報 期限') WHERE cat = 'c1' LIMIT 20",
    "SELECT id, score, generation FROM retrieve(ri{G}, mode => 'dense', text => '補課 安排 公告') LIMIT 20",
    "SELECT id, score, generation FROM retrieve(ri{G}, mode => 'hybrid', text => '延長 期限 的 規定') WHERE cat <> 'c3' LIMIT 20",
];

/// The answers to the test's queries: (id, score) lists, after checking that every row says
/// it came from generation `generation`. `ask` chooses a generation explicitly.
fn answers(db: &Database, ask: Option<u32>, generation: i64) -> Vec<Vec<(Value, Value)>> {
    QUERIES
        .iter()
        .map(|q| {
            let sql = q.replace("{G}", &ask.map_or(String::new(), |g| format!(", generation => {g}")));
            let out = rows(db, &sql);
            assert!(!out.is_empty(), "{sql}");
            assert!(out.iter().all(|r| r[2] == Value::Int(generation)), "{sql}: a row of another generation");
            out.into_iter().map(|r| (r[0].clone(), r[1].clone())).collect()
        })
        .collect()
}

fn status(db: &Database, generation: u32) -> RetrievalStatus {
    db.retrieval_status().into_iter().find(|s| s.name == "ri" && s.generation == generation).unwrap_or_else(|| panic!("no generation {generation}"))
}

const OLD: &str = "CREATE RETRIEVAL INDEX ri ON articles (body) EMBED WITH 'a' FILTER (cat)";
const NEW: &str = "CREATE RETRIEVAL INDEX ri ON articles (body) CHUNK 30 OVERLAP 6 EMBED WITH 'b' FILTER (cat)";
const REBUILD: &str = "ALTER RETRIEVAL INDEX ri REBUILD CHUNK 30 OVERLAP 6 EMBED WITH 'b'";

#[test]
fn a_new_generation_is_built_while_the_old_one_answers_and_both_hold_every_write() {
    let dir = tempfile::tempdir().unwrap();
    let n = 1300;
    // `db` changes generation; `old` keeps the first settings and `new` has the second from
    // the start: what `db` must answer like, before and after the switch
    let db = open(&dir.path().join("db.qsql"), true, true);
    let old = open(&dir.path().join("old.qsql"), true, true);
    let new = open(&dir.path().join("new.qsql"), true, true);
    setup(&db, OLD);
    setup(&old, OLD);
    setup(&new, NEW);
    for d in [&db, &old, &new] {
        d.sql("BEGIN", &[]).unwrap();
        for i in 0..n {
            d.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 4)), Value::Text(body(i, 0))]).unwrap();
        }
        d.sql("COMMIT", &[]).unwrap();
    }
    assert_eq!(answers(&db, None, 1), answers(&old, None, 1));

    db.sql(REBUILD, &[]).unwrap();
    let s = status(&db, 2);
    assert_eq!((s.role, s.rows_done, s.rows_total, s.model.as_deref()), ("building", 0, n as u64, Some("b")));
    assert_eq!(status(&db, 1).role, "serving");
    assert!(fails(&db, "ALTER RETRIEVAL INDEX ri SWITCH").contains("still being filled"));
    assert!(fails(&db, "ALTER RETRIEVAL INDEX ri REBUILD ANALYZER 'cjk_bigram'").contains("keeps two at most"));
    assert!(fails(&db, "ALTER RETRIEVAL INDEX ri ROLLBACK").contains("cannot go back"));

    // filling and embedding a step at a time, with writes in between: the old generation
    // answers throughout, exactly like the database that has nothing else
    let mut steps = 0;
    while status(&db, 2).role == "building" {
        steps += 1;
        assert!(steps < 200, "the generation is never complete: {:?}", status(&db, 2));
        let p = db.embed_step().unwrap();
        assert!(p.filled + p.embedded > 0 || status(&db, 2).role != "building", "a step without progress: {p:?}");
        if steps <= 12 {
            write(&[&db, &old, &new], steps, n);
            old.embed_pending().unwrap();
            new.embed_pending().unwrap();
        }
        assert_eq!(answers(&db, None, 1), answers(&old, None, 1), "step {steps}");
    }
    assert!(steps > 5, "the table was filled in {steps} steps");
    let s = status(&db, 2);
    assert_eq!((s.role, s.rows_done == s.rows_total, s.pending, s.failed), ("ready", true, 0, 0), "{s:?}");
    assert!(s.model_calls > 0 && s.model_chars > 0);
    assert_eq!(s.documents, status(&db, 1).documents);
    assert!(s.chunks > s.documents, "the new generation cuts rows into chunks");

    // before the switch the new generation can be asked for by number: it answers like a
    // database built with the new settings from the start
    assert_eq!(answers(&db, Some(2), 2), answers(&new, None, 1));
    assert_eq!(answers(&db, None, 1), answers(&old, None, 1));
    db.check().unwrap();

    db.sql("ALTER RETRIEVAL INDEX ri SWITCH", &[]).unwrap();
    assert_eq!((status(&db, 2).role, status(&db, 1).role), ("serving", "previous"));
    assert_eq!(answers(&db, None, 2), answers(&new, None, 1));
    // a query vector of the old model is refused by the new generation, though as long
    let v = Value::Vector(Toy(31).embed(&["颱風".to_string()], true).unwrap().pop().unwrap());
    let e = db.sql("SELECT id FROM retrieve(ri, vector => $1, model => 'a') LIMIT 3", &[v.clone()]).unwrap_err().to_string();
    assert!(e.contains("'a'") || e.contains("\"a\""), "{e}");
    db.sql("SELECT id FROM retrieve(ri, vector => $1, model => 'b') LIMIT 3", &[v]).unwrap();

    // writes after the switch reach the generation left behind: going back loses nothing
    for step in 20..26 {
        write(&[&db, &old, &new], step, n);
    }
    for d in [&db, &old, &new] {
        d.embed_pending().unwrap();
    }
    assert_eq!(answers(&db, None, 2), answers(&new, None, 1));
    assert_eq!(answers(&db, Some(1), 1), answers(&old, None, 1));
    db.sql("ALTER RETRIEVAL INDEX ri ROLLBACK", &[]).unwrap();
    assert_eq!(answers(&db, None, 1), answers(&old, None, 1));
    assert_eq!(status(&db, 2).role, "ready");
    db.sql("ALTER RETRIEVAL INDEX ri SWITCH", &[]).unwrap();
    assert_eq!(answers(&db, None, 2), answers(&new, None, 1));

    // the generation left behind is dropped when it is no longer wanted; then there is
    // nothing to go back to, and the index says so
    assert!(fails(&db, "ALTER RETRIEVAL INDEX ri DROP GENERATION 2").contains("answers the queries"));
    db.sql("ALTER RETRIEVAL INDEX ri DROP GENERATION 1", &[]).unwrap();
    assert!(fails(&db, "ALTER RETRIEVAL INDEX ri ROLLBACK").contains("cannot go back"));
    assert!(fails(&db, "SELECT id FROM retrieve(ri, text => 'x', generation => 1) LIMIT 1").contains("no generation 1"));
    assert_eq!(db.retrieval_status().len(), 1);
    write(&[&db, &new], 30, n);
    db.embed_pending().unwrap();
    new.embed_pending().unwrap();
    assert_eq!(answers(&db, None, 2), answers(&new, None, 1));
    db.check().unwrap();
    drop(db);
    // closed and opened again: the second generation is the index
    let db = open(&dir.path().join("db.qsql"), false, true);
    assert_eq!(answers(&db, None, 2), answers(&new, None, 1));
    db.sql("ALTER RETRIEVAL INDEX ri REBUILD ANALYZER 'cjk_bigram'", &[]).unwrap();
    assert_eq!((status(&db, 3).role, status(&db, 3).analyzer.as_str(), status(&db, 3).model.as_deref()), ("building", "cjk_bigram", Some("b")));
    db.sql("DROP RETRIEVAL INDEX ri", &[]).unwrap();
    assert!(db.retrieval_status().is_empty());
    db.check().unwrap();
}

/// The filling's mark is part of each batch's commit: a file copied while the build is under
/// way (what a crash leaves) goes on where the log ends, and so does a file closed and opened.
#[test]
fn filling_goes_on_after_a_crash_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let n = 1300;
    let path = dir.path().join("db.qsql");
    let new = open(&dir.path().join("new.qsql"), true, true);
    setup(&new, NEW);
    let db = open(&path, true, true);
    setup(&db, OLD);
    for d in [&db, &new] {
        d.sql("BEGIN", &[]).unwrap();
        for i in 0..n {
            d.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 4)), Value::Text(body(i, 0))]).unwrap();
        }
        d.sql("COMMIT", &[]).unwrap();
    }
    new.embed_pending().unwrap();
    db.checkpoint().unwrap();
    db.sql(REBUILD, &[]).unwrap();
    db.embed_step().unwrap();
    write(&[&db, &new], 1, n);
    new.embed_pending().unwrap();
    let done = status(&db, 2).rows_done;
    assert!(done > 0 && done < n as u64, "{done} rows after one step");
    // the file as a crash would leave it: everything since the checkpoint is in the log
    let crashed = dir.path().join("crashed.qsql");
    std::fs::copy(&path, &crashed).unwrap();
    for (name, db) in [("after a crash", open(&crashed, false, true)), ("after a restart", {
        drop(db);
        open(&path, false, true)
    })] {
        let s = status(&db, 2);
        assert_eq!((s.role, s.rows_done), ("building", done), "{name}");
        assert_eq!(status(&db, 1).role, "serving", "{name}");
        db.embed_pending().unwrap();
        assert_eq!(status(&db, 2).role, "ready", "{name}: {:?}", status(&db, 2));
        assert_eq!(answers(&db, Some(2), 2), answers(&new, None, 1), "{name}");
        db.sql("ALTER RETRIEVAL INDEX ri SWITCH", &[]).unwrap();
        assert_eq!(answers(&db, None, 2), answers(&new, None, 1), "{name}");
        db.check().unwrap();
    }
}

/// Without `manual_embedding` the database's own thread fills and embeds the generation,
/// while this thread goes on writing.
#[test]
fn the_background_thread_builds_a_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open(&dir.path().join("db.qsql"), true, false));
    setup(&db, "CREATE RETRIEVAL INDEX ri ON articles (body) EMBED WITH 'a' ASYNC FILTER (cat)");
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..2000 {
        db.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(i), Value::Text(format!("c{}", i % 4)), Value::Text(body(i as usize, 0))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    db.sql(REBUILD, &[]).unwrap();
    let started = std::time::Instant::now();
    let mut extra = 0;
    // The writes never stop, so there are nearly always a few chunks whose vectors the
    // background has not got to yet: the generation is seldom "ready" at the moment anyone
    // looks. The switch embeds those last few itself (E13; until then this test waited for
    // a quiet moment, found one on Windows, and never did on Linux).
    loop {
        assert!(started.elapsed().as_secs() < 60, "not built after a minute: {:?}", status(&db, 2));
        db.sql("INSERT INTO articles VALUES ($1, 'c9', $2)", &[Value::Int(10_000 + extra), Value::Text(body(extra as usize, 3))]).unwrap();
        extra += 1;
        let s = status(&db, 2);
        if s.rows_done >= s.rows_total && s.pending < 200 && extra >= 50 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // a writer on another thread keeps going through the switch
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                db.sql("INSERT INTO articles VALUES ($1, 'c8', $2)", &[Value::Int(50_000 + n), Value::Text(body(n as usize, 5))]).unwrap();
                n += 1;
            }
            n
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    db.sql("ALTER RETRIEVAL INDEX ri SWITCH", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    extra += writer.join().unwrap();
    db.embed_pending().unwrap();
    let s = status(&db, 2);
    assert_eq!((s.role, s.documents as i64, s.pending), ("serving", 2000 + extra, 0));
    // every row is found through the new generation (which cuts each into several chunks)
    let found = rows(&db, "SELECT count(*) FROM (SELECT id FROM (SELECT id FROM retrieve(ri, text => '則') LIMIT 100000) y GROUP BY id) x");
    assert_eq!(found[0][0], Value::Int(2000 + extra));
    db.check().unwrap();
}

/// A query never sees two generations: while one thread switches back and forth, every answer
/// another thread gets is one generation's from the first row to the last (spec AT-4 G4).
#[test]
fn a_switch_is_atomic_for_queries_running_at_the_same_time() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db.qsql"), true, true);
    setup(&db, OLD);
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..600 {
        db.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 4)), Value::Text(body(i, 0))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    db.sql(REBUILD, &[]).unwrap();
    db.embed_pending().unwrap();
    let expected = [answers(&db, Some(1), 1), answers(&db, Some(2), 2)];
    assert_ne!(expected[0], expected[1], "the two generations answer alike: the test would see nothing");
    let stop = AtomicBool::new(false);
    let seen = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let mut seen = [0usize; 2];
            while !stop.load(SeqCst) {
                for (i, q) in QUERIES.iter().enumerate() {
                    let out = rows(&db, &q.replace("{G}", ""));
                    let Value::Int(g) = out[0][2] else { panic!("{:?}", out[0]) };
                    assert!(out.iter().all(|r| r[2] == Value::Int(g)), "rows of two generations in one answer: {out:?}");
                    let got: Vec<(Value, Value)> = out.into_iter().map(|r| (r[0].clone(), r[1].clone())).collect();
                    assert_eq!(got, expected[g as usize - 1][i], "an answer that is neither generation's");
                    seen[g as usize - 1] += 1;
                }
            }
            seen
        });
        for i in 0..150 {
            db.sql(if i % 2 == 0 { "ALTER RETRIEVAL INDEX ri SWITCH" } else { "ALTER RETRIEVAL INDEX ri ROLLBACK" }, &[]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.store(true, SeqCst);
        reader.join().unwrap()
    });
    assert!(seen[0] > 20 && seen[1] > 20, "the reader should have met both generations: {seen:?}");
    db.check().unwrap();
}

/// A slow model that counts the texts it is sent.
struct Counted(Arc<std::sync::atomic::AtomicUsize>);

impl Embedder for Counted {
    fn dim(&self) -> usize {
        DIM
    }

    fn embed(&self, texts: &[String], query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        self.0.fetch_add(texts.len(), std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(30));
        Toy(31).embed(texts, query)
    }
}

/// `embed_pending()` while the background thread embeds the same index (what the README
/// shows: start a build, wait for it with `embed_pending()`): each chunk goes to the model
/// once. Without the claim in `embed_batch` both read the same waiting chunks and both sent
/// them, so every chunk was paid for twice.
#[test]
fn embed_pending_and_the_background_thread_send_each_chunk_once() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("db.qsql"), true, false);
    let sent = Arc::new(AtomicUsize::new(0));
    db.register_embedder("counted", Arc::new(Counted(sent.clone())));
    setup(&db, "CREATE RETRIEVAL INDEX ri ON articles (body) FILTER (cat)");
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..300 {
        db.sql("INSERT INTO articles VALUES ($1, $2, $3)", &[Value::Int(i), Value::Text(format!("c{}", i % 4)), Value::Text(body(i as usize, 0))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    db.sql("ALTER RETRIEVAL INDEX ri REBUILD CHUNK 30 OVERLAP 6 EMBED WITH 'counted'", &[]).unwrap();
    // two callers besides the background thread
    std::thread::scope(|s| {
        s.spawn(|| db.embed_pending().unwrap());
        db.embed_pending().unwrap();
    });
    let s = status(&db, 2);
    assert_eq!((s.role, s.pending, s.failed), ("ready", 0, 0), "{s:?}");
    assert!(s.chunks > 300, "rows should be cut into several chunks: {s:?}");
    assert_eq!(sent.load(SeqCst), s.chunks as usize, "texts sent to the model for {} chunks", s.chunks);
    db.sql("ALTER RETRIEVAL INDEX ri SWITCH", &[]).unwrap();
    db.check().unwrap();
}

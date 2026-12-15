//! What a commit takes in memory. One test, alone in its program: it reads the count of the
//! engine's allocator, which every thread of the program shares.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use qsql_core::*;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The highest count of live bytes while `f` runs, read without a pause by another thread.
fn highest_during(f: impl FnOnce()) -> usize {
    let (stop, high) = (AtomicBool::new(false), AtomicUsize::new(alloc::live_bytes()));
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                high.fetch_max(alloc::live_bytes(), Ordering::Relaxed);
                std::hint::spin_loop();
            }
        });
        f();
        stop.store(true, Ordering::Relaxed);
    });
    high.load(Ordering::Relaxed).max(alloc::live_bytes())
}

/// A transaction of rows with vectors, into a table with a retrieval index over them, takes
/// five to six times the size of its rows at the most while it is committed, on top of what
/// the database held before it began. It used to be more than eight: the commit copied
/// every row, text and vector to write them to the log, into a buffer that doubled until it
/// held them, then copied that into the log's frame, and kept all of its operations until
/// the last of them was applied (2,000 rows with vectors of 1024, 9.7 MB: 82.0 MB, then
/// 53.3, and 47.8 since the buffers its postings are sorted in are given back before the
/// approximate index is kept up; the count is the same in every run). And it leaves nothing
/// behind.
#[test]
fn a_commit_takes_some_times_the_size_of_its_rows_and_not_ten() {
    const ROWS: usize = 2000;
    const DIM: usize = 1024;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.qsql");
    let options = Options { memory_budget: Some(64 << 20), manual_embedding: true, ..Options::default() };
    let db = Database::create_with(&path, Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, options).unwrap();
    db.sql(&format!("CREATE TABLE p (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR({DIM}))"), &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX p_ri ON p (body) VECTOR emb", &[]).unwrap();
    let words = ["颱風", "停班", "停課", "公告", "所得稅", "申報", "期限", "捷運", "路線", "半導體", "製程", "憲法", "修正", "棒球", "聯盟", "地震", "規模", "鐵路", "車站", "大學"];
    let mut x = 11u64;
    let mut row = |i: usize| {
        let body: String = (0..120).map(|_| words[(splitmix(&mut x) % words.len() as u64) as usize]).collect::<Vec<_>>().join("");
        let v: Vec<f32> = (0..DIM).map(|_| (splitmix(&mut x) % 2001) as f32 / 1000.0 - 1.0).collect();
        vec![Value::Int(i as i64), Value::Text(body), Value::Vector(v)]
    };
    // a first transaction, so that what a database builds once is there
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..50 {
        db.sql("INSERT INTO p VALUES ($1, $2, $3)", &row(i)).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    db.checkpoint().unwrap();
    let held = db.status().storage.resident_bytes;

    let before = alloc::live_bytes();
    let mut raw = 0usize;
    db.sql("BEGIN", &[]).unwrap();
    for i in 50..50 + ROWS {
        let r = row(i);
        raw += 8 + DIM * 4 + if let Value::Text(t) = &r[1] { t.len() } else { 0 };
        db.sql("INSERT INTO p VALUES ($1, $2, $3)", &r).unwrap();
    }
    let staged = alloc::live_bytes().saturating_sub(before);
    let high = highest_during(|| {
        db.sql("COMMIT", &[]).unwrap();
    })
    .saturating_sub(before);
    let after = alloc::live_bytes().saturating_sub(before);
    let mb = |b: usize| b as f64 / 1e6;
    println!("rows of {:.1} MB: {:.1} MB staged, {:.1} MB at the most while committing ({:.1} times the rows), {:.1} MB after", mb(raw), mb(staged), mb(high), high as f64 / raw as f64, mb(after));
    assert!(staged <= 2 * raw, "the transaction's rows lie in memory {:.1} times", staged as f64 / raw as f64);
    assert!(high <= 7 * raw, "the commit took {:.1} times the size of its rows", high as f64 / raw as f64);

    // What the commit leaves behind once a checkpoint has written its rows: next to nothing.
    // The engine holds what it held before, apart from the page pool, and not the buffers
    // the commit gathered and sorted its postings in (they were kept for the next commit:
    // 13.6 MB here, and 46 MiB for an index after 5,000 passages of text in one commit).
    db.checkpoint().unwrap();
    let left = db.status().storage.resident_bytes.saturating_sub(held);
    println!("{:.2} MB more than before the commit once it is checkpointed", mb(left));
    assert!(left <= raw / 10, "{:.1} MB stay allocated after a commit of {:.1} MB and its checkpoint", mb(left), mb(raw));

    // and they are there
    let n = db.sql("SELECT count(*) FROM p", &[]).unwrap().pop().unwrap().rows;
    assert_eq!(n, vec![vec![Value::Int((50 + ROWS) as i64)]]);
    let found = db.sql("SELECT id FROM retrieve(p_ri, text => '颱風 停課') LIMIT 5", &[]).unwrap().pop().unwrap().rows;
    assert_eq!(found.len(), 5);
    db.check().unwrap();
}

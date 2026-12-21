//! What a commit of text takes in memory, and what it leaves there until a checkpoint has
//! written it. One test, alone in its program, as in `memory.rs`: it reads the count of the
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

/// Passages as a text index sees real ones: made of words of two characters, some of them
/// far more common than others, so that a few terms are everywhere and most are rare (of
/// the terms of 8,000 real passages more than half occur once). `WORDS` and the power are
/// set so that the index of them is about as large as that of real passages of the same
/// length.
fn passage(x: &mut u64, chars: usize) -> String {
    const WORDS: f64 = 3000.0;
    let mut out = String::with_capacity(chars * 3);
    for _ in 0..chars / 2 {
        // a power of a uniform number: the low words are the common ones
        let u = (splitmix(x) % 1_000_000) as f64 / 1_000_000.0;
        let mut w = (u.powi(3) * WORDS) as u64;
        // the word's two characters, the same ones every time
        let mut seed = w.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for _ in 0..2 {
            w = splitmix(&mut seed);
            out.push(char::from_u32(0x4E00 + (w % 3000) as u32).unwrap());
        }
    }
    out
}

/// Rows of text alone, into a table with a retrieval index over them. The index is what
/// takes the memory: every chunk's terms, the postings of every term that changed, the rows
/// and the dictionary of the terms, all of it in memory until a checkpoint writes it.
/// 3,000 passages of 400 characters (3.6 MB) left 77.2 MB there, 21 times their size, and
/// their commit took 116.0 MB at the most. Since each chunk is kept as the checkpoint will
/// write it, a pending posting takes 8 bytes and the table of the changed terms holds
/// boxes, it is 62.1 MB (17 times) and 79.4 at the most; the count is the same in every
/// run. What is left is the index as it is while it can still change: 12 bytes a posting,
/// 240 for each term with more than eight of them, the pages of the terms' rows and of
/// their dictionary. A checkpoint writes it in about half that room (8,000 real passages:
/// 121 MiB in memory, 64 MB in the file).
#[test]
fn a_commit_of_text_leaves_the_index_of_it_and_little_more() {
    const ROWS: usize = 3000;
    const CHARS: usize = 400;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.qsql");
    let options = Options { memory_budget: Some(1 << 30), manual_embedding: true, ..Options::default() };
    let db = Database::create_with(&path, Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }, options).unwrap();
    db.sql("CREATE TABLE p (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX p_ri ON p (body)", &[]).unwrap();
    let mut x = 5u64;
    // a first transaction, so that what a database builds once is there
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..20 {
        db.sql("INSERT INTO p VALUES ($1, $2)", &[Value::Int(i), Value::Text(passage(&mut x, CHARS))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    db.checkpoint().unwrap();
    let held = db.status().storage.resident_bytes;

    let before = alloc::live_bytes();
    let mut raw = 0usize;
    db.sql("BEGIN", &[]).unwrap();
    for i in 20..20 + ROWS {
        let body = passage(&mut x, CHARS);
        raw += 8 + body.len();
        db.sql("INSERT INTO p VALUES ($1, $2)", &[Value::Int(i as i64), Value::Text(body)]).unwrap();
    }
    let high = highest_during(|| {
        db.sql("COMMIT", &[]).unwrap();
    })
    .saturating_sub(before);
    let kept = alloc::live_bytes().saturating_sub(before);
    let mb = |b: usize| b as f64 / 1e6;
    println!("text of {:.1} MB: {:.1} MB at the most while committing ({:.1} times), {:.1} MB kept until a checkpoint ({:.1} times)", mb(raw), mb(high), high as f64 / raw as f64, mb(kept), kept as f64 / raw as f64);
    assert_eq!(db.status().storage.checkpoints, 3, "no checkpoint has written it yet");
    assert!(kept <= 19 * raw, "{:.1} MB stay in memory for {:.1} MB of text until the checkpoint", mb(kept), mb(raw));
    assert!(high <= 25 * raw, "the commit took {:.1} times the size of its text", high as f64 / raw as f64);

    // the program pauses: a checkpoint writes it, and nothing of it stays
    let since = std::time::Instant::now();
    while db.status().storage.checkpoints == 3 {
        assert!(since.elapsed().as_secs() < 60, "a minute without a commit, and no checkpoint");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("written after {:.1} s without a commit", since.elapsed().as_secs_f64());
    let left = db.status().storage.resident_bytes.saturating_sub(held);
    println!("{:.2} MB more than before the commit once it is checkpointed", mb(left));
    assert!(left <= raw / 10, "{:.1} MB stay allocated after a commit of {:.1} MB and its checkpoint", mb(left), mb(raw));

    // and it is there
    let n = db.sql("SELECT count(*) FROM p", &[]).unwrap().pop().unwrap().rows;
    assert_eq!(n, vec![vec![Value::Int((20 + ROWS) as i64)]]);
    // the first words of the first passage find it
    let found = db.sql("SELECT id FROM retrieve(p_ri, text => $1) LIMIT 5", &[Value::Text(passage(&mut 5u64, 6))]).unwrap().pop().unwrap().rows;
    assert_eq!(found.first(), Some(&vec![Value::Int(0)]));
    db.check().unwrap();

    // a commit that leaves little waiting is not worth a checkpoint
    db.sql("INSERT INTO p VALUES (-1, 'short')", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(db.status().storage.checkpoints, 4);
}

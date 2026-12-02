//! Text queries while the index is written (milestone E12). A term changed since the last
//! checkpoint shares its decoded runs with the queries instead of decoding them for each one;
//! what queries hold of a term goes with it when a commit opens it, and comes back to them at
//! the checkpoint. None of that may show in an answer: a database asked after every commit
//! answers exactly, to the last bit of a score, like one that received the same writes and
//! was never asked anything, and like that one closed and opened again.

use qsql_core::*;

const COMMITS: usize = 120;
const ROWS: usize = 40;

fn rand(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (*x ^ (*x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A word of two characters.
fn word(i: usize) -> String {
    let c = |k: usize| char::from_u32(0x4E00 + (k % 900) as u32).unwrap();
    [c(i * 7 + 13), c(i * 31 + 5)].iter().collect()
}

/// A few words are in most rows (their runs grow long and are written in blocks), most words
/// in few (their postings stay in the term's row).
fn frequent(x: &mut u64) -> usize {
    let u = (rand(x) % 1_000_000) as f64 / 1_000_000.0;
    (700.0 * u.powi(3)) as usize
}

fn body(x: &mut u64) -> String {
    let mut s = String::new();
    for _ in 0..5 {
        for _ in 0..(3 + rand(x) % 8) {
            s.push_str(&word(frequent(x)));
        }
        s.push('。');
    }
    s
}

fn create(path: &std::path::Path, budget: Option<usize>) -> Database {
    let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let db = Database::create_with(path, schema, Options { memory_budget: budget, manual_embedding: true, ..Options::default() }).unwrap();
    db.sql("CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX ri ON articles (body)", &[]).unwrap();
    db
}

/// Commit `c`, the same for every database: new rows, new text for some old rows, and some
/// rows gone (their chunks' slots are taken by later rows).
fn commit(db: &Database, c: usize) {
    let mut x = 1000 + c as u64;
    db.sql("BEGIN", &[]).unwrap();
    for i in c * ROWS..(c + 1) * ROWS {
        db.sql("INSERT INTO articles VALUES ($1, $2)", &[Value::Int(i as i64), Value::Text(body(&mut x))]).unwrap();
    }
    if c > 0 {
        for _ in 0..6 {
            let id = (rand(&mut x) % (c * ROWS) as u64) as i64;
            db.sql("UPDATE articles SET body = $1 WHERE id = $2", &[Value::Text(body(&mut x)), Value::Int(id)]).unwrap();
        }
        for _ in 0..3 {
            let id = (rand(&mut x) % (c * ROWS) as u64) as i64;
            db.sql("DELETE FROM articles WHERE id = $1", &[Value::Int(id)]).unwrap();
        }
    }
    db.sql("COMMIT", &[]).unwrap();
}

/// The ten best rows for a question: (id, the bits of the score).
fn ask(db: &Database, question: &str) -> Vec<(i64, u64)> {
    let out = db.sql("SELECT id, score FROM retrieve(ri, mode => 'lexical', text => $1) LIMIT 10", &[Value::Text(question.to_string())]).unwrap().pop().unwrap();
    out.rows
        .iter()
        .map(|r| match (&r[0], &r[1]) {
            (Value::Int(id), Value::Float(score)) => (*id, score.to_bits()),
            other => panic!("{other:?}"),
        })
        .collect()
}

fn answers(db: &Database, questions: &[String]) -> Vec<Vec<(i64, u64)>> {
    questions.iter().map(|q| ask(db, q)).collect()
}

fn asked_after_every_commit(budget: Option<usize>) {
    let dir = tempfile::tempdir().unwrap();
    // common words, words of middling frequency, and both in one question
    let questions: Vec<String> = (0..12).map(|i| format!("{}{}{}", word(i % 4), word(20 + i * 11), word(150 + i * 37))).collect();
    let asked = create(&dir.path().join("asked.qsql"), budget);
    let mut last = Vec::new();
    for c in 0..COMMITS {
        commit(&asked, c);
        // every question finds terms this commit changed: some were asked for before, some
        // never, some changed for the first time since the last checkpoint
        for q in 0..3 {
            ask(&asked, &questions[(c * 3 + q) % questions.len()]);
        }
        if c % 17 == 16 {
            asked.checkpoint().unwrap();
        }
        if ![29, 75, COMMITS - 1].contains(&c) {
            continue;
        }
        let got = answers(&asked, &questions);
        assert!(got.iter().all(|a| a.len() == 10), "every question has ten answers after commit {c}");
        // the same writes into a database nobody asked anything
        let path = dir.path().join(format!("quiet{c}.qsql"));
        let quiet = create(&path, budget);
        for i in 0..=c {
            commit(&quiet, i);
        }
        let want = answers(&quiet, &questions);
        assert_eq!(got, want, "asked after every commit, against never asked (commit {c}, budget {budget:?})");
        // and read from the file alone
        quiet.checkpoint().unwrap();
        drop(quiet);
        let quiet = Database::open_with(&path, Options { memory_budget: budget, manual_embedding: true, ..Options::default() }).unwrap();
        assert_eq!(answers(&quiet, &questions), want, "never asked, opened again (commit {c}, budget {budget:?})");
        // the checkpoint hands the asked database's terms on to its next queries
        asked.checkpoint().unwrap();
        assert_eq!(answers(&asked, &questions), want, "right after a checkpoint (commit {c}, budget {budget:?})");
        last = want;
    }
    asked.check().unwrap();
    drop(asked);
    let asked = Database::open_with(&dir.path().join("asked.qsql"), Options { memory_budget: budget, manual_embedding: true, ..Options::default() }).unwrap();
    assert_eq!(answers(&asked, &questions), last, "the asked database, opened again (budget {budget:?})");
    asked.check().unwrap();
}

#[test]
fn a_database_asked_after_every_commit_answers_like_one_never_asked() {
    asked_after_every_commit(None);
}

#[test]
fn and_so_it_does_under_a_memory_budget() {
    asked_after_every_commit(Some(32 << 20));
}

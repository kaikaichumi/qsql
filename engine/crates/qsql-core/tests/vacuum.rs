//! Compaction: `VACUUM`, and the one a file gets as it closes. The free pages go back to the
//! file system, the database answers as before, and a power loss at any point of it leaves
//! the file as it was or as it was meant to be.

use std::sync::Arc;

use qsql_core::store::io::{Io, SimIo};
use qsql_core::store::PAGE;
use qsql_core::*;

const DIM: usize = 8;

fn schema() -> Schema {
    Schema { dim: DIM, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn options(io: &Arc<SimIo>, budget: Option<usize>, keep_free_pages: bool) -> Options {
    let io: Arc<dyn Io> = io.clone();
    Options { memory_budget: budget, io: Some(io), keep_free_pages, manual_embedding: true, ..Options::default() }
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn vector(seed: u64) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1;
    (0..DIM).map(|_| (splitmix(&mut s) % 2000) as f32 / 1000.0 - 1.0).collect()
}

const WORDS: [&str; 24] = [
    "颱風", "停班", "停課", "所得稅", "申報", "期限", "加班費", "計算", "規定", "標準", "公告", "補助", "申請", "資格", "文件", "審核", "通過", "退件", "補件", "期滿", "alpha", "beta", "gamma", "delta",
];

/// `words` words drawn from `seed`: the first ones of the list far more often than the last.
fn text(seed: u64, words: usize) -> String {
    let mut s = seed | 1;
    let mut out = String::new();
    for _ in 0..words {
        let r = splitmix(&mut s);
        let w = ((r % 24) * ((r >> 8) % 24) / 24) as usize;
        out.push_str(WORDS[w]);
        out.push(' ');
    }
    out
}

/// A row of the table: one in nine has a body of several pages.
fn row(i: i64, version: i64) -> Vec<Value> {
    let seed = (i * 31 + version * 7919) as u64;
    let words = if i % 9 == 4 { 2500 + (i % 7) as usize * 300 } else { 12 + (i % 23) as usize };
    vec![
        Value::Int(i),
        Value::Text(format!("c{}", i % 5)),
        Value::Int(i * 7 % 1000 + version),
        Value::Text(text(seed + 1, 4)),
        Value::Text(text(seed, words)),
        Value::Vector(vector(seed)),
    ]
}

fn insert(db: &Database, from: i64, to: i64, version: i64) {
    db.begin().unwrap();
    for i in from..to {
        db.sql("INSERT OR REPLACE INTO docs VALUES ($1, $2, $3, $4, $5, $6)", &row(i, version)).unwrap();
    }
    db.commit().unwrap();
}

fn document(i: u32, version: i64) -> DocumentInput {
    DocumentInput {
        doc_id: format!("d{i}"),
        version,
        tenant: format!("t{}", i % 2),
        acl: vec![format!("g{}", i % 3)],
        attrs: vec![("n".into(), AttrValue::Int(i as i64))],
        chunks: (0..1 + i % 3).map(|c| ChunkInput { ordinal: c, text: text((i * 13 + c) as u64 + version as u64 * 101, 30 + (i % 40) as usize), vector: vector((i * 3 + c) as u64) }).collect(),
    }
}

fn documents(db: &Database, from: u32, to: u32, version: i64) {
    db.begin().unwrap();
    for i in from..to {
        db.put_document(document(i, version)).unwrap();
    }
    db.commit().unwrap();
}

/// A database with every kind of thing a file holds, written over several checkpoints so
/// that what one wrote lies between what the others freed: a table with short rows and
/// rows of several pages and two indexes, a retrieval index over it with the rows' own
/// vectors, one that cuts the rows into chunks, documents with vectors and access lists,
/// and a commit larger than a log segment. `k` is its size: 10 for a thousand rows.
fn build(db: &Database, k: i64) {
    let d = k as u32 * 40;
    db.sql(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, title TEXT, body TEXT, emb VECTOR(8)); CREATE INDEX docs_cat ON docs (cat, n); \
         CREATE RETRIEVAL INDEX d_ri ON docs (title, body) VECTOR emb MODEL 'own' FILTER (n); \
         CREATE RETRIEVAL INDEX d_lex ON docs (body) CHUNK 300 OVERLAP 30 FILTER (n) TENANT cat",
        &[],
    )
    .unwrap();
    for step in 0..7 {
        insert(db, 1 + step * k * 10, 1 + (step + 1) * k * 10, 1);
        if step % 2 == 0 {
            db.checkpoint().unwrap();
        }
    }
    documents(db, 0, d, 1);
    db.begin().unwrap();
    db.set_membership("u", &["g1".to_string(), "g2".to_string()]).unwrap();
    db.commit().unwrap();
    db.checkpoint().unwrap();
    // one commit of several megabytes: the log gets a segment of that size
    insert(db, 1 + k * 70, 1 + k * 100, 1);
    db.checkpoint().unwrap();
    // rows and documents go and change, here and there
    db.sql("DELETE FROM docs WHERE id % 3 = 0", &[]).unwrap();
    db.checkpoint().unwrap();
    insert(db, k * 20, k * 32, 2);
    db.begin().unwrap();
    for i in (0..d).step_by(2) {
        db.delete_document(&format!("d{i}")).unwrap();
    }
    db.commit().unwrap();
    documents(db, d / 4, d / 4 + d / 8, 2);
    db.sql("UPDATE docs SET n = n + 1 WHERE id % 5 = 1", &[]).unwrap();
    db.checkpoint().unwrap();
    db.sql("DELETE FROM docs WHERE id % 7 = 2", &[]).unwrap();
    db.checkpoint().unwrap();
}

fn digest(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// What the database says, by every way of asking: the same before and after a compaction.
fn answers(db: &Database) -> Vec<String> {
    let rows = |sql: &str, params: &[Value]| format!("{:?}", db.sql(sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows);
    let q = Value::Vector(vector(4242));
    let mut out = vec![
        rows("SELECT count(*), sum(n), sum(length(body)) FROM docs", &[]),
        format!("{:x}", digest(&rows("SELECT id, cat, n, title, body, emb FROM docs ORDER BY id", &[]))),
        rows("SELECT id FROM docs WHERE cat = 'c2' AND n BETWEEN 100 AND 900 ORDER BY n, id", &[]),
        rows("SELECT id, ordinal, score FROM retrieve(d_lex, text => '颱風 所得稅 delta') LIMIT 20", &[]),
        rows("SELECT id, score FROM retrieve(d_lex, text => 'gamma 期滿') WHERE n < 500 AND tenant = 'c1' LIMIT 20", &[]),
        rows("SELECT id, score FROM retrieve(d_ri, text => '補件 退件 beta') LIMIT 20", &[]),
        rows("SELECT id, score FROM retrieve(d_ri, vector => $1, model => 'own') LIMIT 20", std::slice::from_ref(&q)),
        rows("SELECT id, score FROM retrieve(d_ri, text => '審核 通過', vector => $1, model => 'own') WHERE n > 300 LIMIT 20", std::slice::from_ref(&q)),
    ];
    for channel in ["base", "lexical", "dense"] {
        let mut ids: Vec<String> = db.scan(channel).unwrap().into_iter().map(|r| r.0).collect();
        ids.sort();
        out.push(format!("{channel}: {} {:x}", ids.len(), digest(&ids.join(","))));
    }
    for (channel, principal) in [(Channel::Hybrid, Some("u")), (Channel::Lexical, None), (Channel::Dense, Some("u"))] {
        let query = Query { channel, k: 10, principal: principal.map(String::from), text: Some("申請 資格 alpha".into()), vector: Some(vector(7)), filter: None, approx: None, fusion: None, window: None };
        out.push(format!("{:?}", db.search(&query).unwrap().hits));
    }
    out.push(format!("{:?}", db.acl_pairs().unwrap().len()));
    db.check().unwrap();
    out
}

fn free_pages(db: &Database) -> u32 {
    let s = db.status().storage;
    s.pages - s.used_pages
}

#[test]
fn vacuum_gives_the_free_pages_back_and_the_database_answers_as_before() {
    for budget in [None, Some(4 << 20)] {
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("v.qsql", schema(), options(&io, budget, true)).unwrap();
        build(&db, 10);
        let expected = answers(&db);
        let (before, pages) = (io.image().len(), db.status().storage.pages);
        assert!(free_pages(&db) > pages / 4, "{} of {pages} pages free before", free_pages(&db));

        let freed = match db.sql("VACUUM", &[]).unwrap().pop().unwrap() {
            r if r.columns == ["freed_bytes"] => match r.rows[0][0] {
                Value::Int(n) => n as usize,
                ref v => panic!("{v:?}"),
            },
            r => panic!("{:?}", r.columns),
        };
        let after = io.image().len();
        let s = db.status().storage;
        assert_eq!(freed, before - after);
        assert!(after <= s.pages as usize * PAGE && after < before * 3 / 4, "budget {budget:?}: {before} bytes before, {after} after, {} pages", s.pages);
        // what is left free is what a checkpoint needs beside what it replaces
        assert!(free_pages(&db) < 16 + s.pages / 20, "budget {budget:?}: {} of {} pages free after", free_pages(&db), s.pages);
        assert_eq!(answers(&db), expected, "budget {budget:?}");
        // a second one finds next to nothing
        assert!(db.vacuum().unwrap() <= 64 * PAGE as u64);
        assert_eq!(answers(&db), expected);

        // the database goes on: writes, a checkpoint, a close, and opening it again
        insert(&db, 1000, 1100, 3);
        documents(&db, 400, 450, 3);
        db.sql("DELETE FROM docs WHERE id % 11 = 5", &[]).unwrap();
        db.checkpoint().unwrap();
        let expected = answers(&db);
        drop(db);
        for budget in [Some(4 << 20), None] {
            let db = Database::open_with("v.qsql", options(&io, budget, true)).unwrap();
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0);
            assert_eq!(answers(&db), expected, "opened again with budget {budget:?}");
        }
    }
}

#[test]
fn a_file_with_much_free_space_is_made_smaller_as_it_closes() {
    let closed = |keep_free_pages: bool| {
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("v.qsql", schema(), options(&io, None, keep_free_pages)).unwrap();
        build(&db, 10);
        let expected = answers(&db);
        let open = io.image().len();
        drop(db);
        (io, expected, open)
    };
    let (kept, expected, open) = closed(true);
    assert!(kept.image().len() >= open, "nothing is given back when the free pages are to stay");
    let (io, same, _) = closed(false);
    assert_eq!(same, expected);
    let len = io.image().len();
    assert!(len < kept.image().len() * 3 / 4, "{len} bytes closed, {} with the free pages kept", kept.image().len());
    // both open again and say the same; the smaller one has little left to give back
    for (io, small) in [(&kept, false), (&io, true)] {
        let db = Database::open_with("v.qsql", options(io, None, true)).unwrap();
        assert_eq!(answers(&db), expected);
        if small {
            let s = db.status().storage;
            assert!(s.pages - s.used_pages < 64 + s.pages / 20, "{} of {} pages free", s.pages - s.used_pages, s.pages);
        }
    }
}

/// A compaction never leaves a file longer than it found it. Where nothing is free there is
/// nothing to do: a checkpoint writes its snapshot beside the one before it, which in a
/// file without a free page is beyond its end. And once a file is as small as it gets, more
/// compactions leave it as it is.
#[test]
fn a_compaction_never_makes_a_file_longer() {
    // a new file, one with a few rows, one filled once with nothing deleted since
    for rows in [0i64, 50, 4000] {
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
        db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        db.begin().unwrap();
        for i in 0..rows {
            db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(i), Value::Text("短短的一列".repeat(1 + (i % 400) as usize))]).unwrap();
        }
        db.commit().unwrap();
        db.checkpoint().unwrap();
        let mut len = io.image().len();
        for round in 0..6 {
            let freed = db.vacuum().unwrap() as usize;
            let after = io.image().len();
            assert!(after <= len, "{rows} rows, compaction {round}: {len} bytes before, {after} after");
            assert_eq!(freed, len - after, "{rows} rows, compaction {round}");
            len = after;
        }
        // with commits in the log: they go to pages first, and the file is not longer than
        // a checkpoint alone would have left it
        db.sql("INSERT INTO t VALUES (-1, 'one more')", &[]).unwrap();
        db.vacuum().unwrap();
        let with_row = io.image().len();
        assert!(with_row <= len + 4 * PAGE, "{rows} rows: {len} bytes, {with_row} with one more row");
        assert_eq!(db.vacuum().unwrap(), 0, "{rows} rows");
        assert_eq!(io.image().len(), with_row, "{rows} rows");
        db.check().unwrap();
    }
    // after a compaction that had much to do, the next ones change nothing
    let io = Arc::new(SimIo::new());
    let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
    build(&db, 3);
    let expected = answers(&db);
    assert!(db.vacuum().unwrap() > 0);
    let len = io.image().len();
    for round in 0..6 {
        assert_eq!(db.vacuum().unwrap(), 0, "compaction {round} after the first");
        assert_eq!(io.image().len(), len, "compaction {round} after the first");
    }
    assert_eq!(answers(&db), expected);
}

/// One compaction is enough, whatever lies where: the ones after it find nothing to do and
/// leave the file at its length. Databases of many sizes, with their spaces laid out as now
/// and as before E14, so that the log and the blobs of several pages come to lie at many
/// places relative to the end the file can have. (The first build with `VACUUM` passed this
/// for the sizes its tests had. What takes several pages in a row was measured there by a
/// line that the compaction itself had moved down to make room for it: a log that had just
/// got into that room lay above the line, counted as without a place again, and kept the
/// line down. The passes went round until they were used up, the snapshot written behind
/// the log at one of two places in turn, and the next `VACUUM` found the file three pages
/// longer than it had to be.)
#[test]
fn one_compaction_is_enough_at_every_size() {
    for k in 1..=7 {
        for before_e14 in [false, true] {
            let io = Arc::new(SimIo::new());
            let what = format!("size {k}, layouts of before E14: {before_e14}");
            let db = Database::create_with("v.qsql", schema(), Options { layouts_before_e14: before_e14, ..options(&io, None, true) }).unwrap();
            build(&db, k);
            let expected = answers(&db);
            let before = io.image().len();
            let freed = db.vacuum().unwrap() as usize;
            let len = io.image().len();
            assert!(freed > 0 && freed == before - len, "{what}: {before} bytes, {len} after a compaction that said {freed}");
            for round in 0..4 {
                assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len), "{what}: compaction {round} after the first");
            }
            let s = db.status().storage;
            assert!(s.pages - s.used_pages < 90 + s.pages / 20, "{what}: {} of {} pages free", s.pages - s.used_pages, s.pages);
            assert_eq!(answers(&db), expected, "{what}");
            db.check().unwrap();
        }
    }
}

/// After every megabyte written the log goes on in another segment, at the end of a file
/// that has no such room before it, and the segment it leaves is free pages in a row that
/// later writes use in part. `VACUUM` then leaves the file with what it holds, whatever
/// was written since and wherever: the pages in use and the few a checkpoint needs
/// beside them. And the next one finds nothing to do. (The first builds with `VACUUM`
/// moved the log into another megabyte in a row before the end the file could have, and
/// only when its segment began at or beyond that end. A segment that lay across it, which
/// is where a segment taken at the end of a compact file comes to lie once a few rows were
/// written into the hole, stayed, with most of a megabyte of free pages before it:
/// `VACUUM` left 71 free pages in a file of 316, said 0 the next time, and went on leaving
/// them.)
#[test]
fn vacuum_leaves_no_megabyte_where_the_log_went() {
    for rows in [200i64, 2000] {
        for kb in [3usize, 20] {
            for later in [0i64, 1, 4, 12, 30, 60, 120] {
                let ctx = format!("{rows} rows, then {later} of {kb} KB");
                let io = Arc::new(SimIo::new());
                let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
                db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
                db.begin().unwrap();
                for i in 0..rows {
                    db.sql("INSERT INTO notes VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("第 {i} 列 的 文字 ").repeat(40))]).unwrap();
                }
                db.commit().unwrap();
                db.vacuum().unwrap();
                // more than a megabyte of log, the rows as long as they were
                for round in 0..12 {
                    db.sql("UPDATE notes SET body = $1 WHERE id < 120", &[Value::Text(format!("第 {round} 輪 的 文字 ").repeat(40))]).unwrap();
                }
                db.checkpoint().unwrap();
                // and rows into the pages the log has left
                if later > 0 {
                    db.begin().unwrap();
                    for i in 0..later {
                        db.sql("INSERT INTO notes VALUES ($1, $2)", &[Value::Int(100_000 + i), Value::Text(format!("{}{i}", "長".repeat(kb * 340)))]).unwrap();
                    }
                    db.commit().unwrap();
                    db.checkpoint().unwrap();
                }
                let sums = |db: &Database| db.sql("SELECT count(*), sum(length(body)) FROM notes", &[]).unwrap().pop().unwrap().rows;
                let expected = sums(&db);
                let before = io.image().len();
                let said = db.vacuum().unwrap() as usize;
                let len = io.image().len();
                assert_eq!(said, before - len, "{ctx}");
                let s = db.status().storage;
                let free = s.pages - s.used_pages;
                // a checkpoint's snapshot and directory, and a 64th of the pages in use
                assert!(free <= s.used_pages / 64 + 12, "{ctx}: {free} of {} pages free after VACUUM", s.pages);
                assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len), "{ctx}");
                assert_eq!(sums(&db), expected, "{ctx}");
                db.check().unwrap();
                drop(db);
                let db = Database::open_with("v.qsql", options(&io, Some(4 << 20), true)).unwrap();
                assert_eq!(sums(&db), expected, "{ctx}");
                assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len), "{ctx}");
            }
        }
    }
}

/// A database that holds little is a small file, when it is made and after it has been
/// written to for a while: the log begins in one page, goes on in segments that are each
/// twice as long as the one before, and what it leaves goes as the file closes. (Until
/// 0.14.0 every segment of the log was a megabyte: a new database was a file of a
/// megabyte, with one row or none, and stayed at more than that whatever it held.)
#[test]
fn a_database_that_holds_little_is_a_small_file() {
    let io = Arc::new(SimIo::new());
    let pages = |io: &Arc<SimIo>| io.image().len().div_ceil(PAGE);
    let rows = |db: &Database| db.sql("SELECT count(*), sum(length(body)) FROM notes", &[]).unwrap().pop().unwrap().rows;
    {
        let db = Database::create_with("v.qsql", schema(), options(&io, None, false)).unwrap();
        // (5 pages; 67 until 0.14.0)
        assert!(pages(&io) <= 8, "a new database: {} pages", pages(&io));
        db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        for i in 0..50 {
            db.sql("INSERT INTO notes VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("note {i} with a few words"))]).unwrap();
        }
    }
    assert!(pages(&io) <= 12, "fifty short rows: {} pages", pages(&io));
    // written to and closed, again and again: a quarter of a megabyte of log each time,
    // which the open file is longer by
    for round in 0..6 {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        for r in 0..400 {
            db.sql("UPDATE notes SET body = $1 WHERE id = $2", &[Value::Text(format!("round {round} {r} {}", "x".repeat(700))), Value::Int(r % 50)]).unwrap();
        }
        assert!(pages(&io) > 16 && pages(&io) < 48, "round {round}, open: {} pages", pages(&io));
        drop(db);
        assert!(pages(&io) <= 16, "round {round}, closed: {} pages", pages(&io));
    }
    // and four megabytes of it in one session
    let expected = {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        for r in 0..6000 {
            db.sql("UPDATE notes SET body = $1 WHERE id = $2", &[Value::Text(format!("long {r} {}", "y".repeat(700))), Value::Int(r % 50)]).unwrap();
        }
        assert!(pages(&io) > 256, "{} pages", pages(&io));
        rows(&db)
    };
    assert!(pages(&io) <= 16, "after four megabytes of log, closed: {} pages", pages(&io));
    let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
    assert_eq!(rows(&db), expected);
    assert_eq!(expected[0][0], Value::Int(50));
    db.check().unwrap();
    // nothing left for a `VACUUM` to do, and the file is not longer for having been asked
    let len = io.image().len();
    assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len));
}

/// The pages of the log's segment count as free when a file closes, all but one, for the
/// session that wrote to it. A session that only read leaves the file as it is, byte for
/// byte, though the log lies in a megabyte of it: nothing is written to a file for having
/// been looked at. (A file of an earlier version stays one that version opens, too.)
#[test]
fn a_file_that_was_only_read_is_left_as_it_is() {
    let io = Arc::new(SimIo::new());
    let sums = |db: &Database| db.sql("SELECT count(*), sum(length(body)) FROM notes", &[]).unwrap().pop().unwrap().rows;
    let update = |db: &Database, round: i64| {
        for i in 0..60 {
            db.sql("UPDATE notes SET body = $1 WHERE id = $2", &[Value::Text(format!("{round} {i} ").repeat(2500)), Value::Int(i)]).unwrap();
        }
    };
    {
        // some 20 MB of rows, compact; then more than a megabyte of log, so that the log
        // is in a segment of a megabyte, and the file closed as it is
        let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
        db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        db.begin().unwrap();
        for i in 0..800i64 {
            db.sql("INSERT INTO notes VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("{i} ").repeat(4500))]).unwrap();
        }
        db.commit().unwrap();
        db.vacuum().unwrap();
        update(&db, 1);
        update(&db, 2);
        // (the segments before one of a megabyte hold 63 pages together)
        assert!(db.status().storage.wal_bytes_since_checkpoint > 64 * PAGE as u64);
    }
    let image = io.image();
    let pages = (image.len() / PAGE) as u32;
    // read, with the options a program has that asks for nothing
    let expected = {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        let s = db.status().storage;
        let free = s.pages - s.used_pages;
        // what a close would go by: fewer free pages than a tenth, and more with the log's
        assert!(free * 10 < s.pages && (free + 63) * 10 >= s.pages, "{free} of {} pages free", s.pages);
        sums(&db)
    };
    assert!(io.image() == image, "a file that was read and closed is not the bytes it was");
    // written to, one row: the megabyte of the log goes as the file closes
    {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        db.sql("UPDATE notes SET body = body || 'x' WHERE id = 5", &[]).unwrap();
    }
    let after = (io.image().len() / PAGE) as u32;
    assert!(after + 48 < pages, "{pages} pages, {after} after a session that wrote one row");
    let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
    assert_eq!(sums(&db)[0], vec![expected[0][0].clone(), match expected[0][1] { Value::Int(n) => Value::Int(n + 1), _ => unreachable!() }]);
    db.check().unwrap();
}

/// The same where most of the file is free pages (three quarters of the rows deleted by a
/// session that kept its free pages): a session that only reads leaves them, and the bytes.
/// The next one that writes a row gives them back as it closes. (Until this was so, a
/// file of which a tenth was free was made smaller by whoever closed it, and a file of an
/// earlier version was this version's from then on, for having been read.)
#[test]
fn a_file_that_was_only_read_keeps_its_free_pages_until_a_session_writes() {
    let io = Arc::new(SimIo::new());
    let sums = |db: &Database| db.sql("SELECT count(*), sum(length(body)) FROM notes", &[]).unwrap().pop().unwrap().rows;
    {
        let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
        db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        db.begin().unwrap();
        for i in 0..400i64 {
            db.sql("INSERT INTO notes VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("{i} ").repeat(4500))]).unwrap();
        }
        db.commit().unwrap();
        db.checkpoint().unwrap();
        db.sql("DELETE FROM notes WHERE id >= 100", &[]).unwrap();
    }
    let image = io.image();
    let pages = (image.len() / PAGE) as u32;
    let expected = {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        let s = db.status().storage;
        assert!((s.pages - s.used_pages) * 2 > s.pages, "{} of {} pages free", s.pages - s.used_pages, s.pages);
        // every kind of reading, and a transaction that changes nothing in the end
        db.check().unwrap();
        db.begin().unwrap();
        db.sql("DELETE FROM notes WHERE id = 7", &[]).unwrap();
        db.rollback().unwrap();
        sums(&db)
    };
    assert!(io.image() == image, "a file that was read and closed is not the bytes it was");
    {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        db.sql("UPDATE notes SET body = body || 'x' WHERE id = 5", &[]).unwrap();
    }
    let after = (io.image().len() / PAGE) as u32;
    assert!(after * 2 < pages, "{pages} pages, {after} after a session that wrote one row");
    let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
    assert_eq!(sums(&db)[0], vec![expected[0][0].clone(), match expected[0][1] { Value::Int(n) => Value::Int(n + 1), _ => unreachable!() }]);
    db.check().unwrap();
}

/// A commit that changed nothing is not a write: a transaction that only read, one with
/// nothing in it, statements that found no row to change, `IF NOT EXISTS` of what is there
/// and `IF EXISTS` of what is not. The log stays where it was and the database at the
/// commit it was at, and a session of nothing else leaves the file byte for byte. (Each of
/// these used to be a frame in the log and a sync: half a millisecond for `BEGIN; SELECT;
/// COMMIT`, and a file that was only read in that way had been written to.)
#[test]
fn a_commit_that_changed_nothing_writes_nothing() {
    let io = Arc::new(SimIo::new());
    {
        let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
        db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT)", &[]).unwrap();
        db.sql("CREATE INDEX notes_tag ON notes (tag)", &[]).unwrap();
        db.begin().unwrap();
        for i in 0..400i64 {
            db.sql("INSERT INTO notes VALUES ($1, $2, $3)", &[Value::Int(i), Value::Text(format!("{i} ").repeat(4500)), Value::Text(format!("t{}", i % 7))]).unwrap();
        }
        db.commit().unwrap();
        db.checkpoint().unwrap();
        // most of the file is free pages, which a session that wrote would give back
        db.sql("DELETE FROM notes WHERE id >= 100", &[]).unwrap();
    }
    let image = io.image();
    {
        let db = Database::open_with("v.qsql", options(&io, None, false)).unwrap();
        let csn = db.status().csn;
        db.begin().unwrap();
        db.sql("SELECT count(*), sum(length(body)) FROM notes", &[]).unwrap();
        assert_eq!(db.commit().unwrap(), csn);
        db.begin().unwrap();
        assert_eq!(db.commit().unwrap(), csn);
        // statements outside a transaction are a commit each
        for sql in [
            "DELETE FROM notes WHERE id = -1",
            "DELETE FROM notes WHERE id > 5000",
            "UPDATE notes SET body = 'x' WHERE id = -1",
            "UPDATE notes SET tag = 'x' WHERE tag = 'no such tag'",
            "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT)",
            "CREATE INDEX IF NOT EXISTS notes_tag ON notes (tag)",
            "DROP TABLE IF EXISTS nothing",
            "DROP INDEX IF EXISTS nothing",
        ] {
            db.sql(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(db.status().csn, csn, "{sql}");
        }
        // and several of them in one transaction
        db.begin().unwrap();
        db.sql("DELETE FROM notes WHERE id = -1", &[]).unwrap();
        db.sql("UPDATE notes SET body = 'x' WHERE id > 5000", &[]).unwrap();
        assert_eq!(db.commit().unwrap(), csn);
        assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0);
        // none of which ends the next transaction's chances, or is one
        assert!(matches!(db.commit(), Err(Error::NoTransaction)));
    }
    assert!(io.image() == image, "a session whose commits changed nothing wrote to the file");

    // a commit that changes something is one as before, also right after those
    let db = Database::open_with("v.qsql", options(&io, None, true)).unwrap();
    let csn = db.status().csn;
    db.sql("DELETE FROM notes WHERE id = -1", &[]).unwrap();
    db.begin().unwrap();
    db.sql("SELECT count(*) FROM notes", &[]).unwrap();
    db.sql("UPDATE notes SET body = 'changed' WHERE id = 3", &[]).unwrap();
    assert_eq!(db.commit().unwrap(), csn + 1);
    assert!(db.status().storage.wal_bytes_since_checkpoint > 0);
    drop(db);
    assert!(io.image() != image);
    let db = Database::open_with("v.qsql", options(&io, None, true)).unwrap();
    assert_eq!(db.status().csn, csn + 1);
    assert_eq!(db.sql("SELECT body FROM notes WHERE id = 3", &[]).unwrap().pop().unwrap().rows, vec![vec![Value::Text("changed".into())]]);
    db.check().unwrap();
}

/// A file that was not closed in order is opened with commits in its log, and compacted
/// before anything else is done: what the log held is written first, the database answers
/// as before, and so does the file when it is opened again. The same for a file whose
/// process ended without closing it and that is merely opened and closed: the log is in a
/// checkpoint afterwards and the next open has nothing to replay. (The first build with
/// `VACUUM` took such a file for checkpointed. Its compaction wrote what the log held, went
/// on to move what lay at the end of the file, and read from pages it had not written yet.)
#[test]
fn a_file_opened_with_a_log_is_compacted_like_any_other() {
    for before_e14 in [false, true] {
        // (a budget under which a commit of this size is not followed by a checkpoint)
        for budget in [None, Some(256 << 20)] {
            let what = format!("layouts of before E14: {before_e14}, budget {budget:?}");
            let opts = |io: &Arc<SimIo>| Options { layouts_before_e14: before_e14, ..options(io, budget, true) };
            let io = Arc::new(SimIo::new());
            let db = Database::create_with("v.qsql", schema(), opts(&io)).unwrap();
            build(&db, 2);
            // rows, long rows, documents and deletions that only the log holds
            insert(&db, 300, 340, 5);
            documents(&db, 500, 520, 3);
            db.sql("DELETE FROM docs WHERE id % 11 = 3", &[]).unwrap();
            db.begin().unwrap();
            db.delete_document("d3").unwrap();
            db.commit().unwrap();
            let expected = answers(&db);
            assert!(db.status().storage.wal_bytes_since_checkpoint > 0, "{what}");
            // the process ends here: nothing is closed
            std::mem::forget(db);
            let image = io.image();

            let io = Arc::new(SimIo::from_image(image.clone()));
            let db = Database::open_with("v.qsql", opts(&io)).unwrap();
            assert!(db.status().storage.wal_bytes_since_checkpoint > 0, "{what}: a log was replayed");
            assert_eq!(answers(&db), expected, "{what}");
            db.vacuum().unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0, "{what}");
            assert_eq!(answers(&db), expected, "{what}: after the compaction");
            let len = io.image().len();
            assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len), "{what}");
            drop(db);
            let db = Database::open_with("v.qsql", opts(&io)).unwrap();
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0, "{what}");
            assert_eq!(answers(&db), expected, "{what}: opened again");
            drop(db);

            // opened and closed, nothing else
            let io = Arc::new(SimIo::from_image(image));
            drop(Database::open_with("v.qsql", opts(&io)).unwrap());
            let db = Database::open_with("v.qsql", opts(&io)).unwrap();
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0, "{what}: the close before wrote no checkpoint");
            assert_eq!(answers(&db), expected, "{what}: opened, closed and opened");
        }
    }
}

/// A file as a version before 0.14.0 left it: the rows of the terms in one array, every
/// chunk's blob with a frequency beside each term, long rows whole in their blobs. This
/// version reads it as it is, and what it makes there (here a second retrieval index) is
/// laid out as now, beside the rest. `VACUUM` writes all of it as now: the file answers the
/// same, says that nothing of the older kind is left, and is smaller than the same file
/// compacted by a program that leaves the layouts alone. With and without a memory budget.
#[test]
fn a_compaction_writes_a_file_of_before_e14_in_the_layouts_of_now() {
    let older = |io: &Arc<SimIo>, budget| Options { layouts_before_e14: true, ..options(io, budget, true) };
    let io = Arc::new(SimIo::new());
    {
        let db = Database::create_with("v.qsql", schema(), older(&io, None)).unwrap();
        build(&db, 4);
        assert!(db.status().storage.older_layouts);
    }
    let image = io.image();
    // what is done to it below, by a program that lays out what it makes as before E14 and
    // leaves the layouts alone: the file that program compacts it to
    let kept = {
        let io = Arc::new(SimIo::from_image(image.clone()));
        let db = Database::open_with("v.qsql", older(&io, None)).unwrap();
        db.sql("CREATE RETRIEVAL INDEX d_new ON docs (title) FILTER (n)", &[]).unwrap();
        insert(&db, 5, 15, 3);
        db.vacuum().unwrap();
        assert!(db.status().storage.older_layouts);
        drop(db);
        io.image().len()
    };
    for budget in [None, Some(3 << 20)] {
        let io = Arc::new(SimIo::from_image(image.clone()));
        let db = Database::open_with("v.qsql", options(&io, budget, true)).unwrap();
        assert!(db.status().storage.older_layouts, "{budget:?}");
        let expected = answers(&db);
        // an index made now lies beside the older ones, and a row changed now beside the
        // rows that lie whole in their blobs
        db.sql("CREATE RETRIEVAL INDEX d_new ON docs (title) FILTER (n)", &[]).unwrap();
        insert(&db, 5, 15, 3);
        let top = |db: &Database| db.sql("SELECT id, score FROM retrieve(d_new, text => '颱風 申報') LIMIT 20", &[]).unwrap().pop().unwrap().rows;
        let (mixed, new_index) = (answers(&db), top(&db));
        assert!(mixed != expected && !new_index.is_empty());
        db.checkpoint().unwrap();
        assert!(db.status().storage.older_layouts, "{budget:?}: a checkpoint alone leaves the layouts");
        let before = io.image().len();
        let freed = db.vacuum().unwrap() as usize;
        let len = io.image().len();
        assert_eq!(freed, before - len, "{budget:?}");
        assert!(!db.status().storage.older_layouts, "{budget:?}");
        assert_eq!((answers(&db), top(&db)), (mixed.clone(), new_index.clone()), "{budget:?}");
        db.check().unwrap();
        // the same after the file was closed, and the compactions that follow find nothing
        drop(db);
        let db = Database::open_with("v.qsql", options(&io, budget, true)).unwrap();
        assert!(!db.status().storage.older_layouts, "{budget:?}");
        assert_eq!((answers(&db), top(&db)), (mixed.clone(), new_index.clone()), "{budget:?}");
        assert_eq!((db.vacuum().unwrap(), io.image().len()), (0, len), "{budget:?}");
        db.check().unwrap();
        // changes go on as in any file
        insert(&db, 20, 30, 4);
        db.sql("DELETE FROM docs WHERE id % 4 = 1", &[]).unwrap();
        db.checkpoint().unwrap();
        db.check().unwrap();
        // smaller than the same content in the layouts of before: by little here, where
        // most of the file is rows of a table (386 pages for 390; the files of
        // `tests/upgrade.rs`, most of them index, lose a tenth to a quarter)
        assert!(len < kept, "{budget:?}: {len} bytes in the layouts of now, {kept} as it was");
    }
}

/// The power goes at one I/O call after another of the compaction that writes a file of
/// before 0.14.0 in the layouts of now. The file opens, holds what it held in the one kind
/// of layout or the other, and a compaction then finishes the work.
#[test]
fn a_power_loss_while_the_layouts_are_brought_up_loses_nothing() {
    let io = Arc::new(SimIo::new());
    {
        let db = Database::create_with("v.qsql", schema(), Options { layouts_before_e14: true, ..options(&io, None, true) }).unwrap();
        build(&db, 2);
    }
    let image = io.image();
    let (expected, calls, small) = {
        let io = Arc::new(SimIo::from_image(image.clone()));
        let db = Database::open_with("v.qsql", options(&io, None, true)).unwrap();
        let expected = answers(&db);
        let before = io.calls();
        db.vacuum().unwrap();
        (expected, io.calls() - before, io.image().len())
    };
    assert!(calls > 100, "{calls} calls");
    let step = (calls / 200).max(1);
    let points: Vec<u64> = (1..=calls).filter(|k| *k <= 60 || *k + 30 > calls || k % step == 0).collect();
    let (mut older, mut newer) = (0, 0);
    for &k in &points {
        let io = Arc::new(SimIo::from_image(image.clone()));
        let db = Database::open_with("v.qsql", options(&io, if k % 3 == 0 { Some(3 << 20) } else { None }, true)).unwrap();
        io.fail_after(k);
        let r = db.vacuum();
        assert!(r.is_err() && io.is_down(), "call {k} of {calls}: {r:?}");
        // nothing is asked of a database whose compaction failed while it was writing the layouts
        drop(db);
        io.crash(k * 104_729);
        let db = Database::open_with("v.qsql", options(&io, if k % 2 == 0 { Some(4 << 20) } else { None }, true)).unwrap_or_else(|e| panic!("after a power loss at call {k}: {e}"));
        assert_eq!(answers(&db), expected, "after a power loss at call {k} of {calls}");
        db.check().unwrap_or_else(|e| panic!("after a power loss at call {k}: {e}"));
        if db.status().storage.older_layouts {
            older += 1;
        } else {
            newer += 1;
        }
        db.vacuum().unwrap_or_else(|e| panic!("a compaction after a power loss at call {k}: {e}"));
        assert!(!db.status().storage.older_layouts, "after a power loss at call {k}");
        assert_eq!(answers(&db), expected, "compacted after a power loss at call {k}");
        let len = io.image().len();
        assert!(len <= small + small / 10, "after a power loss at call {k}: {len} bytes, {small} without one");
    }
    assert!(older > 0 && newer > 0, "{older} power losses left the file in the older layouts, {newer} in those of now");
}

/// Rows too long for a leaf lie as small blobs in pages they share. Every second one
/// deleted leaves no page free, only pages half dead: moving the end of the file down, as a
/// file gets it when it closes, gains nothing there. `VACUUM` writes what lives in such pages
/// again, and the file gets smaller. Pages that are not full for another reason (three such
/// blobs do not fit where two lie) are left alone, by this one and the next.
#[test]
fn what_died_in_shared_pages_comes_back() {
    for budget in [None, Some(4 << 20)] {
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("v.qsql", schema(), options(&io, budget, false)).unwrap();
        db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        let mut seed = 11u64;
        for start in (0..4000i64).step_by(500) {
            db.begin().unwrap();
            for i in start..start + 500 {
                // 2.1 to 6 KiB: beside the leaf, several to a shared page
                let body = "共用頁裡的一列".repeat(100 + (splitmix(&mut seed) % 190) as usize);
                db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(i), Value::Text(body)]).unwrap();
            }
            db.commit().unwrap();
        }
        // the file is as small as it gets, and then every second row goes
        db.vacuum().unwrap();
        db.sql("DELETE FROM t WHERE id % 2 = 1", &[]).unwrap();
        let sums = |db: &Database| db.sql("SELECT count(*), sum(id), sum(length(body)) FROM t", &[]).unwrap().pop().unwrap().rows;
        let held = sums(&db);
        // closing gives the free pages back, and leaves the half dead ones as they are
        drop(db);
        let closed = io.image().len();
        let db = Database::open_with("v.qsql", options(&io, budget, true)).unwrap();
        let st = db.status().storage;
        assert!(free_pages(&db) < st.pages / 8, "budget {budget:?}: {} of {} pages free after closing", free_pages(&db), st.pages);

        let freed = db.vacuum().unwrap() as usize;
        let after = io.image().len();
        assert_eq!(freed, closed - after, "budget {budget:?}");
        assert!(after < closed * 3 / 4, "budget {budget:?}: {closed} bytes closed, {after} after VACUUM");
        assert_eq!(sums(&db), held, "budget {budget:?}");
        db.check().unwrap();
        for round in 0..3 {
            assert_eq!(db.vacuum().unwrap(), 0, "budget {budget:?}, compaction {round} after the first");
            assert_eq!(io.image().len(), after, "budget {budget:?}, compaction {round} after the first");
        }
        drop(db);
        let db = Database::open_with("v.qsql", options(&io, budget, true)).unwrap();
        assert_eq!(sums(&db), held, "budget {budget:?}, reopened");
        db.check().unwrap();
    }
}

/// What a compaction returns is what the file lost by it, as its length before and after
/// tells, also when changes lay in the log only: those go to pages first, which takes room,
/// and what is counted starts before that. A file that came out longer gives 0.
#[test]
fn a_compaction_says_what_the_file_lost_with_changes_in_the_log_too() {
    for retain in [0u64, 8 << 20] {
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("v.qsql", schema(), Options { log_retain_bytes: retain, ..options(&io, None, true) }).unwrap();
        db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        let mut seed = 5u64;
        db.begin().unwrap();
        for i in 0..2000i64 {
            let body = "共用頁裡的一列".repeat(100 + (splitmix(&mut seed) % 190) as usize);
            db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(i), Value::Text(body)]).unwrap();
        }
        db.commit().unwrap();
        db.vacuum().unwrap();
        let said = |db: &Database, what: &str| {
            let before = io.image().len();
            let freed = db.vacuum().unwrap() as usize;
            let after = io.image().len();
            assert_eq!(freed, before.saturating_sub(after), "log kept {retain}, {what}: {before} bytes before, {after} after");
            (before, after)
        };
        // every second row deleted, and no checkpoint since
        db.sql("DELETE FROM t WHERE id % 2 = 1", &[]).unwrap();
        let (before, after) = said(&db, "rows deleted");
        assert!(after < before, "log kept {retain}: {before} bytes before, {after} after");
        // rows that need pages a small file does not have
        db.begin().unwrap();
        for i in 10_000..10_040i64 {
            db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(i), Value::Text("跨頁的一列".repeat(2000))]).unwrap();
        }
        db.commit().unwrap();
        let (before, after) = said(&db, "rows written");
        assert!(after > before, "log kept {retain}: {before} bytes before, {after} after");
        said(&db, "nothing since");
        // and a few rows written again
        db.sql("UPDATE t SET body = body || '改' WHERE id % 50 = 0", &[]).unwrap();
        said(&db, "rows written again");
        assert_eq!(db.vacuum().unwrap(), 0, "log kept {retain}");
        db.check().unwrap();
    }
}

/// The power goes at one I/O call after another of a compaction (at every one of them, or,
/// were there more than some 250, at every one of the first and last forty and every few
/// between). The file opens, holds what it held, and a compaction
/// then runs to its end.
#[test]
fn a_power_loss_anywhere_in_a_compaction_loses_nothing() {
    let io = Arc::new(SimIo::new());
    let db = Database::create_with("v.qsql", schema(), options(&io, None, true)).unwrap();
    build(&db, 3);
    let expected = answers(&db);
    let image = io.image();
    // how many calls the whole of it makes
    let calls = {
        let before = io.calls();
        db.vacuum().unwrap();
        io.calls() - before
    };
    let small = io.image().len();
    drop(db);
    assert!(calls > 100, "{calls} calls");
    let step = (calls / 250).max(1);
    let points: Vec<u64> = (1..=calls).filter(|k| *k <= 40 || *k + 40 > calls || k % step == 0).collect();
    let (mut whole, mut cut) = (0, 0);
    for &k in &points {
        let io = Arc::new(SimIo::from_image(image.clone()));
        let db = Database::open_with("v.qsql", options(&io, None, true)).unwrap();
        io.fail_after(k);
        let r = db.vacuum();
        assert!(r.is_err() && io.is_down(), "call {k} of {calls}: {r:?}");
        drop(db);
        io.crash(k * 7919);
        let db = Database::open_with("v.qsql", options(&io, if k % 2 == 0 { Some(4 << 20) } else { None }, true)).unwrap_or_else(|e| panic!("after a power loss at call {k}: {e}"));
        assert_eq!(answers(&db), expected, "after a power loss at call {k} of {calls}");
        if io.image().len() < image.len() {
            cut += 1;
        } else {
            whole += 1;
        }
        // and the next one gets there
        db.vacuum().unwrap_or_else(|e| panic!("a compaction after a power loss at call {k}: {e}"));
        assert_eq!(answers(&db), expected, "compacted after a power loss at call {k}");
        let len = io.image().len();
        assert!(len <= small + small / 10, "after a power loss at call {k}: {len} bytes, {small} without one");
    }
    assert!(whole > 0 && cut > 0, "{whole} power losses left the file whole, {cut} left it shorter");
}

//! Format upgrade (spec AT-7 P3, first step): a file written by qsql 0.6.0 (format
//! qsql-e5.5/1, no tables) opens as it is, with its log replayed when it was not closed
//! cleanly, answers the same queries, and is written in the current format by its next
//! checkpoint. The fixtures in tests/data were written by the released 0.6.0 wheel. The same
//! holds for files of qsql 0.7.0 (format qsql-e7/1: one retrieval space and tables), written by
//! the 0.7.0 wheel, and of qsql 0.8.0 (format qsql-e8/1: retrieval indexes over tables, posting
//! runs of 12 bytes a posting with deletions marked in place), written by the 0.8.0 wheel.
//!
//! Since 0.14.0 (format qsql-e14/1) there is a second step: what the earlier versions wrote
//! stays laid out as they wrote it until a `VACUUM` writes it in the layouts of now. The
//! last two tests hold that for the files of every format, those of 0.13.0 among them
//! (tests/data/e11_*.qsql, written by the engine of the tag v0.13.0).

use qsql_core::*;

fn vec8(i: u32) -> Vec<f32> {
    (0..8).map(|d| ((i * 7 + d * 3) % 11) as f32 / 11.0).collect()
}

fn check(db: &Database, what: &str) {
    let st = db.status();
    assert_eq!((st.csn >= 3, st.documents, st.chunks), (true, 29, 57), "{what}");
    assert_eq!(st.format, "qsql-e14/1");
    assert!(st.fusion_profile.is_some(), "{what}: the fusion profile");
    db.check().unwrap();
    let q = |channel, k| Query { channel, k, principal: None, text: Some("颱風".into()), vector: Some(vec8(3)), filter: None, approx: None, fusion: None, window: None };
    // chunk 0 of every document but the replaced doc05 and the deleted doc06
    let lexical = db.search(&q(Channel::Lexical, 100)).unwrap();
    assert_eq!(lexical.hits.len(), 28, "{what}");
    assert!(lexical.hits.iter().all(|h| h.doc_id != "doc05" && h.doc_id != "doc06"));
    let dense = db.search(&q(Channel::Dense, 1)).unwrap();
    // the first of the chunks whose vector equals the query (doc02 chunk 1, doc03 chunk 0, ...)
    assert_eq!(dense.hits[0].chunk_id, "doc02#1#1", "{what}");
    assert!(dense.hits[0].score.abs() < 1e-6);
    assert_eq!(db.chunk_text("doc05#2#0").unwrap().as_deref(), Some("更新 後 的 內容"));
    assert_eq!(db.chunk_text("doc05#1#0").unwrap(), None);
    // amy is in g1: the odd documents, and doc05 since its second version
    let amy = db.search(&Query { principal: Some("amy".into()), ..q(Channel::Hybrid, 100) }).unwrap();
    assert!(!amy.hits.is_empty() && amy.hits.iter().all(|h| h.doc_id == "doc05" || h.doc_id[3..].parse::<u32>().unwrap() % 2 == 1), "{what}");
    assert!(db.acl_pairs().unwrap().contains(&("doc07".to_string(), "g9".to_string())));
    let r = db.sql("SELECT doc_id FROM retrieve(mode => 'lexical', text => '更新') WHERE year = 2099 AND source = 'new' LIMIT 5", &[]).unwrap();
    assert_eq!(r[0].rows, vec![vec![Value::Text("doc05".into())]], "{what}");
}

#[test]
fn files_written_by_e55_open_and_upgrade_in_place() {
    for name in ["e55_clean.qsql", "e55_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        {
            let db = Database::open(&path).unwrap();
            check(&db, name);
            assert!(db.sql("SELECT tables()", &[]).unwrap()[0].rows.is_empty());
            // new kinds of data next to the old
            db.sql("CREATE TABLE meta (doc TEXT PRIMARY KEY, cat TEXT); INSERT INTO meta VALUES ('doc03', 'x'), ('doc09', 'x'), ('doc10', 'y')", &[]).unwrap();
            db.sql("PUT DOCUMENT 'new1' VERSION 1 TENANT 't1' ACL ('g1') ATTRS (year => 2026, source => 'e7') CHUNKS ((0, '升級 之後 寫入', $1))", &[Value::Vector(vec8(77))]).unwrap();
        } // closing writes the checkpoint in the current format
        for budget in [None, Some(32 << 20)] {
            let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
            let st = db.status();
            assert_eq!((st.documents, st.chunks), (30, 58));
            assert_eq!(st.storage.wal_bytes_since_checkpoint, 0);
            let r = db.sql("SELECT r.doc_id, m.cat FROM retrieve(mode => 'lexical', text => '颱風') r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 5", &[]).unwrap();
            let mut docs: Vec<String> = r[0].rows.iter().map(|row| format!("{:?}", row[0])).collect();
            docs.sort();
            assert_eq!(docs, vec!["Text(\"doc03\")", "Text(\"doc09\")"], "{name} budget {budget:?}");
            assert_eq!(db.chunk_text("new1#1#0").unwrap().as_deref(), Some("升級 之後 寫入"));
            db.sql("BEGIN; DELETE DOCUMENT 'new1'; COMMIT", &[]).unwrap();
            db.sql("BEGIN; PUT DOCUMENT 'new1' VERSION 1 TENANT 't1' ACL ('g1') ATTRS (year => 2026, source => 'e7') CHUNKS ((0, '升級 之後 寫入', $1)); COMMIT", &[Value::Vector(vec8(77))]).unwrap();
        }
    }
}

#[test]
fn files_written_by_e7_open_and_upgrade_in_place() {
    let count = |db: &Database, sql: &str| match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    };
    for name in ["e7_clean.qsql", "e7_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        {
            let db = Database::open(&path).unwrap();
            check(&db, name);
            // the table as 0.7.0 left it: 200 rows, ten deleted, one added, a column added
            assert_eq!(count(&db, "SELECT count(*) FROM notes"), 191, "{name}");
            assert_eq!(count(&db, "SELECT count(*) FROM notes WHERE cat = 'c2' AND n = 2"), 6, "{name}: through the index");
            let r = db.sql("SELECT n, tag FROM notes WHERE id IN (7, 500) ORDER BY id", &[]).unwrap().pop().unwrap().rows;
            assert_eq!(r, vec![vec![Value::Int(99), Value::Text("none".into())], vec![Value::Int(0), Value::Text("last".into())]], "{name}");
            // what this version adds, over the old rows
            db.sql("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (cat)", &[]).unwrap();
        }
        for budget in [None, Some(32 << 20)] {
            let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0);
            check(&db, name);
            assert_eq!(count(&db, "SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE cat = 'c1' LIMIT 500) x"), 19, "{name} budget {budget:?}");
            db.check().unwrap();
            db.sql("UPDATE notes SET body = body || ' 補充' WHERE id = 11", &[]).unwrap();
        }
    }
}

/// What the 0.8.0 wheel answered right after writing the fixtures (scratchpad
/// make_e8_fixture.py printed it): the same must come out of this version, scores to the bit.
#[test]
fn files_written_by_e8_open_and_upgrade_in_place() {
    let count = |db: &Database, sql: &str| match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    };
    let facts = |db: &Database, what: &str, extra: i64| {
        let over = |text: &str, cond: &str| count(db, &format!("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '{text}'){cond} LIMIT 2000) x"));
        assert_eq!(count(db, "SELECT count(*) FROM notes"), 793 + extra, "{what}");
        assert_eq!(over("颱風", " WHERE cat = 'c1'"), 89, "{what}");
        assert_eq!(over("颱風", ""), 354 + extra, "{what}");
        assert_eq!(over("tax", ""), 439, "{what}");
        assert_eq!(over("補充說明", ""), 20, "{what}");
        assert_eq!(over("補課", ""), 20, "{what}");
        if extra == 0 {
            let top = db.sql("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3", &[]).unwrap().pop().unwrap().rows;
            assert_eq!(top, vec![vec![Value::Int(15), Value::Float(36.720922261617815)], vec![Value::Int(16), Value::Float(36.720922261617815)], vec![Value::Int(1), Value::Float(4.280957664403779)]], "{what}");
        }
        let st = db.retrieval_status();
        assert_eq!((st[0].name.as_str(), st[0].chunks as i64, st[0].documents as i64), ("notes_ri", 793 + extra, 793 + extra), "{what}");
        db.check().unwrap();
    };
    for name in ["e8_clean.qsql", "e8_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        {
            let db = Database::open(&path).unwrap();
            check(&db, name);
            facts(&db, name, 0);
        } // closing writes the checkpoint; nothing changed, so the old runs stay as they are
        {
            let db = Database::open_with(&path, Options { memory_budget: Some(32 << 20), ..Options::default() }).unwrap();
            assert_eq!(db.status().storage.wal_bytes_since_checkpoint, 0);
            check(&db, name);
            facts(&db, name, 0);
            // changes on top of the old runs: deletes of postings the old base runs hold, new
            // rows in new and (after the checkpoint) reused slots
            db.sql("DELETE FROM notes WHERE id IN (21, 25, 100, 102)", &[]).unwrap();
            db.sql("INSERT INTO notes VALUES (9001, 'c1', '颱風 來襲 的 新 筆記', 1), (9002, 'c2', 'a note about tax', 2)", &[]).unwrap();
            db.checkpoint().unwrap();
            db.sql("INSERT INTO notes VALUES (21, 'c1', '筆記 第 21 則：颱風 假 與 所得稅 申報 的 規定', 0), (25, 'c0', '筆記 第 25 則：颱風 假 與 所得稅 申報 的 規定', 4), (100, 'c0', 'note 100 about typhoon leave and tax filing', 2), (102, 'c2', 'note 102 about typhoon leave and tax filing', 4)", &[]).unwrap();
            db.sql("DELETE FROM notes WHERE id IN (9002)", &[]).unwrap();
            // 9001 stays: one more row, and one more about the typhoon in c1
            let over = |text: &str, cond: &str| count(&db, &format!("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '{text}'){cond} LIMIT 2000) x"));
            assert_eq!((count(&db, "SELECT count(*) FROM notes"), over("颱風", ""), over("颱風", " WHERE cat = 'c1'"), over("tax", "")), (794, 355, 90, 439), "{name}");
            db.check().unwrap();
        }
        for budget in [None, Some(32 << 20)] {
            let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
            assert_eq!(db.status().format, "qsql-e14/1");
            let over = |text: &str, cond: &str| count(&db, &format!("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '{text}'){cond} LIMIT 2000) x"));
            assert_eq!((count(&db, "SELECT count(*) FROM notes"), over("颱風", ""), over("颱風", " WHERE cat = 'c1'"), over("tax", ""), over("補課", "")), (794, 355, 90, 439, 20), "{name} budget {budget:?}");
            check(&db, name);
            db.sql("DELETE FROM notes WHERE id = 9001; INSERT INTO notes VALUES (9001, 'c1', '颱風 來襲 的 新 筆記', 1)", &[]).unwrap();
        }
        // with the row put back as it was written first, the old answers again
        let db = Database::open(&path).unwrap();
        db.sql("DELETE FROM notes WHERE id = 9001", &[]).unwrap();
        facts(&db, name, 0);
    }
}

/// Files of qsql 0.9.0 (format qsql-e9/1: packed runs, terms in their rows), written by the
/// 0.9.0 wheel with scratchpad make_e9_fixture.py, which printed what 0.9.0 answered. Their
/// common terms have more than a thousand postings, so the runs this version writes for them
/// are in blocks.
#[test]
fn files_written_by_e9_open_and_upgrade_in_place() {
    let count = |db: &Database, sql: &str| match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    };
    let facts = |db: &Database, what: &str| {
        let over = |text: &str, cond: &str| count(db, &format!("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '{text}'){cond} LIMIT 5000) x"));
        assert_eq!(count(db, "SELECT count(*) FROM notes"), 2683, "{what}");
        assert_eq!((over("颱風", " WHERE cat = 'c1'"), over("颱風", ""), over("tax", ""), over("補充說明", ""), over("補課", "")), (299, 1194, 1489, 62, 62), "{what}");
        let top = db.sql("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3", &[]).unwrap().pop().unwrap().rows;
        assert_eq!(top, vec![vec![Value::Int(15), Value::Float(43.25601857793451)], vec![Value::Int(16), Value::Float(43.25601857793451)], vec![Value::Int(1), Value::Float(4.361240533141487)]], "{what}");
        db.check().unwrap();
    };
    for name in ["e9_clean.qsql", "e9_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        for budget in [None, Some(32 << 20)] {
            let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
            check(&db, name);
            facts(&db, &format!("{name} budget {budget:?}"));
        }
        {
            // every row rewritten twice: the long runs are merged and written anew, in blocks
            let db = Database::open_with(&path, Options { memory_budget: Some(32 << 20), ..Options::default() }).unwrap();
            for suffix in [" x", ""] {
                db.sql(&format!("UPDATE notes SET body = replace(body, ' x', '') || '{suffix}'"), &[]).unwrap();
                db.checkpoint().unwrap();
            }
            facts(&db, name);
            db.sql("DELETE FROM notes WHERE id % 9 = 4", &[]).unwrap();
            db.check().unwrap();
        }
        for budget in [Some(32 << 20), None] {
            let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
            assert_eq!(db.status().format, "qsql-e14/1");
            let n = count(&db, "SELECT count(*) FROM notes");
            assert_eq!(count(&db, "SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '筆記 note 颱風') LIMIT 5000) x"), n, "{name} budget {budget:?}: every row is found by its text");
            db.check().unwrap();
        }
    }
}

/// Files of qsql 0.10.0 (format qsql-e10/1), written by the 0.10.0 wheel with scratchpad
/// make_e10_fixture.py, which printed what 0.10.0 answered. This version reads them as they
/// are, and its retrieval index, which has no record of generations, gets a second one.
#[test]
fn files_written_by_e10_open_and_take_a_new_generation() {
    let count = |db: &Database, sql: &str| match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    };
    let facts = |db: &Database, generation: &str, what: &str| {
        let over = |text: &str, cond: &str| count(db, &format!("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '{text}'{generation}){cond} LIMIT 5000) x"));
        assert_eq!((count(db, "SELECT count(*) FROM notes"), over("颱風", " WHERE cat = 'c1'"), over("颱風", ""), over("tax", "")), (2683, 299, 1194, 1489), "{what}");
        let top = db.sql(&format!("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排'{generation}) LIMIT 3"), &[]).unwrap().pop().unwrap().rows;
        assert_eq!(top, vec![vec![Value::Int(15), Value::Float(43.25601857793451)], vec![Value::Int(16), Value::Float(43.25601857793451)], vec![Value::Int(1), Value::Float(4.361240533141487)]], "{what}");
    };
    for name in ["e10_clean.qsql", "e10_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        let manual = |budget| Options { memory_budget: budget, manual_embedding: true, ..Options::default() };
        {
            let db = Database::open_with(&path, manual(None)).unwrap();
            check(&db, name);
            facts(&db, "", name);
            let st = db.retrieval_status();
            assert_eq!((st.len(), st[0].generation, st[0].role), (1, 1, "serving"), "{name}");
            // the same settings again: a second generation that must answer like the first
            db.sql("ALTER RETRIEVAL INDEX notes_ri REBUILD", &[]).unwrap();
            db.embed_step().unwrap();
            assert_eq!(db.retrieval_status()[1].role, "building", "{name}");
        } // closed while the generation is being filled
        {
            let db = Database::open_with(&path, manual(Some(32 << 20))).unwrap();
            assert_eq!(db.status().format, "qsql-e14/1");
            facts(&db, "", name);
            db.embed_pending().unwrap();
            assert_eq!(db.retrieval_status()[1].role, "ready", "{name}: {:?}", db.retrieval_status()[1]);
            facts(&db, ", generation => 2", name);
            db.sql("ALTER RETRIEVAL INDEX notes_ri SWITCH; ALTER RETRIEVAL INDEX notes_ri DROP GENERATION 1", &[]).unwrap();
            facts(&db, "", name);
            db.check().unwrap();
        }
        let db = Database::open_with(&path, manual(None)).unwrap();
        let st = db.retrieval_status();
        assert_eq!((st.len(), st[0].generation, st[0].role), (1, 2, "serving"), "{name}");
        facts(&db, "", name);
        check(&db, name);
    }
}

/// What the versions before 0.14.0 wrote stays laid out as they wrote it (the rows of the
/// terms in one array, every chunk's blob with a frequency beside each term, long rows whole
/// in their blobs) until a `VACUUM`, which writes it as this version does. The files of
/// every earlier format, closed in order and not: they say that they hold such layouts,
/// answer the same before and after, and say so no more, also when opened again; and each
/// is about as large as the same file compacted by a program that leaves the layouts alone,
/// or smaller. (The files that were not closed in order are the ones the first build with
/// `VACUUM` failed on, in either program: it took a file opened with a log for one that had
/// its checkpoint, wrote what the log held during the compaction, and read that back from
/// pages that were not in the file yet: "checksum mismatch".)
#[test]
fn a_compaction_writes_the_files_of_every_earlier_version_as_this_one_does() {
    for name in ["e55_clean.qsql", "e55_log.qsql", "e7_clean.qsql", "e7_log.qsql", "e8_clean.qsql", "e8_log.qsql", "e9_clean.qsql", "e9_log.qsql", "e10_clean.qsql", "e10_log.qsql", "e11_clean.qsql", "e11_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let (path, twin) = (dir.path().join(name), dir.path().join("twin.qsql"));
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name);
        std::fs::copy(&fixture, &path).unwrap();
        std::fs::copy(&fixture, &twin).unwrap();
        let manual = |budget, before_e14| Options { memory_budget: budget, manual_embedding: true, layouts_before_e14: before_e14, ..Options::default() };
        let kept = {
            let db = Database::open_with(&twin, manual(None, true)).unwrap();
            db.vacuum().unwrap();
            assert!(db.status().storage.older_layouts, "{name}");
            check(&db, name);
            drop(db);
            std::fs::metadata(&twin).unwrap().len()
        };
        let tables = |db: &Database| format!("{:?}", db.sql("SELECT tables()", &[]).unwrap());
        let (len, before) = {
            let db = Database::open_with(&path, manual(None, false)).unwrap();
            assert!(db.status().storage.older_layouts, "{name}");
            check(&db, name);
            let before = tables(&db);
            // (a file that was not closed in order is shorter than its checkpoint leaves it)
            let freed = db.vacuum().unwrap();
            assert!((freed > 0 || name.ends_with("_log.qsql")) && !db.status().storage.older_layouts, "{name}: {freed} bytes");
            check(&db, name);
            assert_eq!((db.vacuum().unwrap(), tables(&db)), (0, before.clone()), "{name}");
            drop(db);
            (std::fs::metadata(&path).unwrap().len(), before)
        };
        // files of a megabyte gain nothing, and are some pages longer: the rows of the
        // terms take five arrays for one, each with a page that is not full, and small blobs
        // written in another order share their pages less well (seven pages at most here).
        // The larger files here are a tenth to a quarter smaller
        let larger = ["e9", "e10", "e11"].iter().any(|v| name.starts_with(v));
        assert!(if larger { len * 20 <= kept * 19 } else { len <= kept + 8 * 16384 }, "{name}: {len} bytes in the layouts of now, {kept} as it was");
        for budget in [Some(32 << 20), None] {
            let db = Database::open_with(&path, manual(budget, false)).unwrap();
            assert!(!db.status().storage.older_layouts, "{name}");
            check(&db, name);
            assert_eq!(tables(&db), before, "{name}");
            // and it is written to like any file
            db.sql("PUT DOCUMENT 'after' VERSION 1 TENANT 't1' ACL ('g1') ATTRS (year => 2026, source => 'now') CHUNKS ((0, '之後 寫入 的 文件', $1))", &[Value::Vector(vec8(5))]).unwrap();
            db.checkpoint().unwrap();
            db.sql("DELETE DOCUMENT 'after'", &[]).unwrap();
            db.checkpoint().unwrap();
            check(&db, name);
        }
    }
}

/// One number over every row of `papers`, in the order of the key (as the program that wrote
/// the fixtures computes it).
fn papers_digest(db: &Database) -> u64 {
    let rows = db.sql("SELECT id, title, body, emb, tag FROM papers ORDER BY id", &[]).unwrap().pop().unwrap().rows;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3);
        }
        h = (h ^ 0xFF).wrapping_mul(0x0000_0100_0000_01B3);
    };
    for row in &rows {
        for v in row {
            match v {
                Value::Null => eat(&[]),
                Value::Int(n) => eat(&n.to_le_bytes()),
                Value::Text(t) => eat(t.as_bytes()),
                Value::Vector(x) => eat(&x.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>()),
                other => panic!("{other:?}"),
            }
        }
    }
    h
}

/// Files of qsql 0.13.0 (format qsql-e11/1, which 0.11.0 and 0.12.0 write as well): the
/// version people have, so the files this one will meet. Written by
/// tests/data/make/make_e11_fixture.rs, linked against the engine of the tag v0.13.0, which
/// printed what 0.13.0 answered. They hold what E14 lays out anew as 0.13.0 itself wrote it:
/// rows too long for a leaf, whole in their blobs (some longer than a page, some written
/// again as the other kind), the rows of the terms and the chunks of three spaces (an index
/// that was rebuilt and switched, one with a second generation that waits for its switch),
/// and free pages and log segments as 0.13.0 leaves them, which never gave a page back.
/// This version answers as 0.13.0 did when it opens them, after the `VACUUM` that writes
/// them in the layouts of now, after the waiting generation has been switched to, and when
/// it writes to them afterwards; and the file is smaller, by more than a quarter where
/// 0.13.0 had closed it (6.6 MB come to 4.1; a program that compacts and leaves the layouts
/// alone comes to 5.3).
#[test]
fn files_written_by_0_13_answer_the_same_in_the_layouts_of_now() {
    let pvec = |k: u32| Value::Vector((0..8).map(|d| (((k * k + k * 37 + d * 29 + d * d * k) % 211) as f64 / 211.0) as f32).collect());
    let rows = |db: &Database, sql: &str, params: &[Value]| format!("{:?}", db.sql(sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows);
    let generations = |db: &Database| db.retrieval_status().iter().map(|s| (s.name.clone(), s.generation, s.role, s.documents, s.chunks)).collect::<Vec<_>>();
    // what make_e11_fixture printed, line for line
    let facts = |db: &Database, what: &str| {
        check(db, what);
        assert_eq!(rows(db, "SELECT count(*), sum(n) FROM notes", &[]), "[[Int(262), Int(877)]]", "{what}");
        assert_eq!(rows(db, "SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE cat = 'c1' LIMIT 5000) x", &[]), "[[Int(30)]]", "{what}");
        assert_eq!(rows(db, "SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3", &[]), "[[Int(15), Float(30.625157784659933)], [Int(16), Float(30.625157784659933)], [Int(1), Float(4.1004791322106495)]]", "{what}");
        assert_eq!(rows(db, "SELECT count(*), sum(length(body)), max(length(body)), count(body) FROM papers", &[]), "[[Int(54), Int(137443), Int(12778), Int(53)]]", "{what}");
        assert_eq!(papers_digest(db), 0x1186d21d56b62e8c, "{what}: the rows of papers");
        assert_eq!(rows(db, "SELECT id, score FROM retrieve(papers_ri, text => '颱風 w17 詞5') LIMIT 4", &[]), "[[Int(56), Float(4.302324430421835)], [Int(21), Float(4.275796924404506)], [Int(46), Float(4.089326762976012)], [Int(12), Float(2.7092389447515104)]]", "{what}");
        assert_eq!(rows(db, "SELECT count(*) FROM (SELECT id FROM retrieve(papers_ri, text => '補課 x7') WHERE tag = 't2' LIMIT 5000) x", &[]), "[[Int(13)]]", "{what}");
        assert_eq!(rows(db, "SELECT id, score FROM retrieve(papers_ri, vector => $1) LIMIT 4", &[pvec(77)]), "[[Int(43), Float(0.5326221585273743)], [Int(19), Float(0.6143064498901367)], [Int(1), Float(0.6357957124710083)], [Int(42), Float(0.6420007944107056)]]", "{what}");
        assert_eq!(rows(db, "SELECT id FROM retrieve(papers_ri, text => '所得稅 w123', vector => $1) LIMIT 5", &[pvec(9)]), "[[Int(31)], [Int(2)], [Int(33)], [Int(19)], [Int(16)]]", "{what}");
        assert_eq!(rows(db, "SELECT tag, count(*), sum(length(body)) FROM papers GROUP BY tag ORDER BY tag", &[]), "[[Text(\"t0\"), Int(14), Int(30146)], [Text(\"t1\"), Int(13), Int(37826)], [Text(\"t2\"), Int(13), Int(34282)], [Text(\"t3\"), Int(14), Int(35189)]]", "{what}");
        assert_eq!(rows(db, "SELECT length(body), substr(body, 1, 12) FROM papers WHERE id = 499", &[]), "[[Int(12753), Text(\"論文 499 第 1 版\")]]", "{what}");
        assert_eq!(rows(db, "SELECT count(*) FROM papers WHERE length(body) < 400", &[]), "[[Int(9)]]", "{what}");
    };
    for name in ["e11_clean.qsql", "e11_log.qsql"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name), &path).unwrap();
        let written = std::fs::metadata(&path).unwrap().len();
        let manual = |budget| Options { memory_budget: budget, manual_embedding: true, keep_free_pages: true, ..Options::default() };
        let as_written = vec![("notes_ri".to_string(), 2, "serving", 262, 262), ("papers_ri".to_string(), 1, "serving", 54, 54), ("papers_ri".to_string(), 2, "ready", 54, 54)];
        for budget in [None, Some(32 << 20)] {
            // as 0.13.0 left it (opened with its log the first time, where it has one)
            let db = Database::open_with(&path, manual(budget)).unwrap();
            assert!(db.status().storage.older_layouts, "{name}");
            assert_eq!(generations(&db), as_written, "{name}");
            facts(&db, &format!("{name} as 0.13.0 wrote it, budget {budget:?}"));
        }
        {
            let db = Database::open_with(&path, manual(Some(32 << 20))).unwrap();
            let freed = db.vacuum().unwrap();
            let len = std::fs::metadata(&path).unwrap().len();
            // (of what is left, 1 MiB is the log's segment; the file that was not closed in
            // order is shorter than its checkpoint leaves it)
            let bound = if name.ends_with("_log.qsql") { written } else { written * 3 / 4 };
            assert!(!db.status().storage.older_layouts && len < bound && freed > 0, "{name}: {written} bytes as 0.13.0 left it, {len} now ({freed} given back)");
            assert_eq!(generations(&db), as_written, "{name}");
            facts(&db, &format!("{name} in the layouts of now"));
            assert_eq!(db.vacuum().unwrap(), 0, "{name}");
        }
        {
            let db = Database::open_with(&path, manual(None)).unwrap();
            assert!(!db.status().storage.older_layouts, "{name}");
            facts(&db, &format!("{name} opened again"));
            // the generation 0.13.0 filled and left waiting: it answers like the one that serves
            db.sql("ALTER RETRIEVAL INDEX papers_ri SWITCH; ALTER RETRIEVAL INDEX papers_ri DROP GENERATION 1", &[]).unwrap();
            assert_eq!(generations(&db)[1], ("papers_ri".to_string(), 2, "serving", 54, 54), "{name}");
            facts(&db, &format!("{name} with the second generation serving"));
            db.checkpoint().unwrap();
            // and the rows are written to like any others: long ones made longer, a short one
            // long, a long one short; rows deleted and added
            db.sql("UPDATE papers SET body = body || ' 補記 zzaddendum' WHERE id % 5 = 0", &[]).unwrap();
            db.sql("UPDATE papers SET body = substr(body, 1, 200) WHERE id = 499; UPDATE papers SET body = body || body || body || body || body || body || body || body WHERE id = 6", &[]).unwrap();
            db.checkpoint().unwrap();
            db.sql("DELETE FROM papers WHERE id % 7 = 3", &[]).unwrap();
            db.sql("INSERT INTO papers VALUES (600, '之後 寫入 的 論文', $1, $2, 't9')", &[Value::Text("新 的 內容 zzaddendum ".repeat(400)), pvec(600)]).unwrap();
            db.check().unwrap();
            db.vacuum().unwrap();
            db.check().unwrap();
        }
        for budget in [Some(32 << 20), None] {
            let db = Database::open_with(&path, manual(budget)).unwrap();
            assert_eq!(db.status().format, "qsql-e14/1");
            check(&db, name);
            let n = rows(&db, "SELECT count(*) FROM papers", &[]);
            assert_eq!(rows(&db, "SELECT count(*) FROM (SELECT id FROM retrieve(papers_ri, text => '論文') LIMIT 5000) x", &[]), n, "{name} budget {budget:?}: every row is found by its title");
            // the rows written to above are found by the word they got: 0, 5, 15, 25, 30, 35 and
            // 55 (0.13.0 deleted 40 and 50, the body of 20 is NULL, 10, 45 and 500 were deleted
            // above), and the new row
            let found = rows(&db, "SELECT id FROM retrieve(papers_ri, text => 'zzaddendum') ORDER BY id LIMIT 5000", &[]);
            assert_eq!(found, rows(&db, "SELECT id FROM papers WHERE body LIKE '%zzaddendum%' ORDER BY id", &[]), "{name} budget {budget:?}");
            assert_eq!(found, "[[Int(0)], [Int(5)], [Int(15)], [Int(25)], [Int(30)], [Int(35)], [Int(55)], [Int(600)]]", "{name} budget {budget:?}");
            assert_eq!(rows(&db, "SELECT length(body) FROM papers WHERE id = 499", &[]), "[[Int(200)]]", "{name}");
            db.check().unwrap();
        }
    }
}

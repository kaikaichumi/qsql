//! Format upgrade (spec AT-7 P3, first step): a file written by qsql 0.6.0 (format
//! qsql-e5.5/1, no tables) opens as it is, with its log replayed when it was not closed
//! cleanly, answers the same queries, and is written in the current format by its next
//! checkpoint. The fixtures in tests/data were written by the released 0.6.0 wheel. The same
//! holds for files of qsql 0.7.0 (format qsql-e7/1: one retrieval space and tables), written by
//! the 0.7.0 wheel, and of qsql 0.8.0 (format qsql-e8/1: retrieval indexes over tables, posting
//! runs of 12 bytes a posting with deletions marked in place), written by the 0.8.0 wheel.

use qsql_core::*;

fn vec8(i: u32) -> Vec<f32> {
    (0..8).map(|d| ((i * 7 + d * 3) % 11) as f32 / 11.0).collect()
}

fn check(db: &Database, what: &str) {
    let st = db.status();
    assert_eq!((st.csn >= 3, st.documents, st.chunks), (true, 29, 57), "{what}");
    assert_eq!(st.format, "qsql-e11/1");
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
            assert_eq!(db.status().format, "qsql-e11/1");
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
            assert_eq!(db.status().format, "qsql-e11/1");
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
            assert_eq!(db.status().format, "qsql-e11/1");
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

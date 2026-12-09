//! Writes tests/data/e11_clean.qsql and e11_log.qsql: what qsql 0.13.0 leaves in a file
//! (format qsql-e11/1, which 0.11.0 and 0.12.0 write too). Built against the `qsql-core` of
//! the tag v0.13.0 (a binary of a package of its own with a path dependency on
//! `engine/crates/qsql-core` of `git archive v0.13.0`, and `serde_json`), run as
//! `make_e11 <directory> clean` and `make_e11 <directory> log`; it prints what 0.13.0
//! answers, which tests/upgrade.rs holds this version to.
//!
//! The documents are those of the earlier fixtures (see make_e10_fixture.py), so the same
//! checks apply. New here: a table whose rows are too long for a leaf (0.13.0 writes such a
//! row whole into a blob, with its first 1,000 bytes a second time in the leaf), some of
//! them longer than a page, with a vector column and a retrieval index over both; an index
//! that has been rebuilt and switched (generation 2 serves), and one with a second
//! generation that is filled and not switched to.
use qsql_core::{AttrType, AttrValue, ChunkInput, Database, DocumentInput, Options, Schema, StatsScope, Value, FORMAT};

fn vec8(i: u32) -> Vec<f32> {
    (0..8).map(|d| (((i * 7 + d * 3) % 11) as f64 / 11.0) as f32).collect()
}

/// The vector of a paper: unlike `vec8`, hardly two of them are equally far from a query.
fn pvec(k: u32) -> Vec<f32> {
    (0..8).map(|d| (((k * k + k * 37 + d * 29 + d * d * k) % 211) as f64 / 211.0) as f32).collect()
}

fn note(i: u32) -> String {
    if i % 2 == 1 {
        format!("筆記 第 {i} 則：颱風 假 與 所得稅 申報 的 規定")
    } else {
        format!("note {i} about typhoon leave and tax filing")
    }
}

/// The body of paper `i` in its `version`: every sixth short enough for the leaf, of the
/// others every 19th longer than a page, the rest 2 to 4 KB.
pub fn paper(i: u32, version: u32) -> String {
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ ((i as u64) << 20) ^ version as u64;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let target = match (i % 6, i % 19) {
        (0, _) => 300,
        (_, 5) => 17_500,
        _ => 2_100 + (rnd() % 1_600) as usize,
    };
    let common = ["颱風", "停班停課", "所得稅", "申報", "補課", "安排", "研究", "方法", "結果", "討論"];
    let mut s = format!("論文 {i} 第 {version} 版：");
    while s.len() < target {
        match rnd() % 4 {
            0 => s.push_str(common[(rnd() % 10) as usize]),
            1 => s.push_str(&format!("w{}", rnd() % 4000)),
            2 => s.push_str(&format!("x{}", rnd() % 60)),
            _ => s.push_str(&format!("詞{}", rnd() % 900)),
        }
        s.push(' ');
    }
    s
}

/// One number over every row of `papers`, in the order of the key.
fn digest(db: &Database) -> u64 {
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (out, mode) = (&args[1], args[2].as_str());
    assert_eq!(FORMAT, "qsql-e11/1");
    let path = std::path::Path::new(out).join(format!("e11_{mode}.qsql"));
    let _ = std::fs::remove_file(&path);
    let schema = Schema { dim: 8, attrs: vec![("year".into(), AttrType::Int), ("source".into(), AttrType::Text)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
    let db = Database::create_with(&path, schema, Options { manual_embedding: true, ..Options::default() }).unwrap();
    let run = |sql: &str| db.sql(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));

    db.begin().unwrap();
    for i in 0..30u32 {
        db.put_document(DocumentInput {
            doc_id: format!("doc{i:02}"),
            version: 1,
            tenant: if i % 3 != 0 { "t1" } else { "t2" }.into(),
            acl: vec![if i % 2 == 1 { "g1" } else { "g2" }.into()],
            attrs: vec![("year".into(), AttrValue::Int(2000 + i as i64)), ("source".into(), AttrValue::Text(format!("s{}", i % 4)))],
            chunks: vec![
                ChunkInput { ordinal: 0, text: format!("颱風 停班停課 公告 {i}"), vector: vec8(i) },
                ChunkInput { ordinal: 1, text: format!("所得稅 申報 期限 {i}"), vector: vec8(i + 100) },
            ],
        })
        .unwrap();
    }
    db.set_membership("amy", &["g1".to_string()]).unwrap();
    db.commit().unwrap();

    run("CREATE TABLE notes (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT, n INTEGER DEFAULT 0)");
    run("CREATE INDEX notes_cat ON notes (cat, n)");
    run("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (cat)");
    for start in (0..300u32).step_by(100) {
        db.begin().unwrap();
        for i in start..start + 100 {
            db.sql("INSERT INTO notes VALUES ($1, $2, $3, $4)", &[Value::Int(i as i64), Value::Text(format!("c{}", i % 5)), Value::Text(note(i)), Value::Int((i % 7) as i64)]).unwrap();
        }
        db.commit().unwrap();
    }
    run("DELETE FROM notes WHERE id % 10 = 3");
    run("UPDATE notes SET body = body || ' 補充說明' WHERE id % 50 = 1");

    run("CREATE TABLE papers (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT, emb VECTOR(8), tag TEXT)");
    run("CREATE INDEX papers_tag ON papers (tag)");
    run("CREATE RETRIEVAL INDEX papers_ri ON papers (title, body) VECTOR emb FILTER (tag)");
    let insert = |i: u32, version: u32| {
        db.sql(
            "INSERT INTO papers VALUES ($1, $2, $3, $4, $5)",
            &[Value::Int(i as i64), Value::Text(format!("第 {i} 篇 論文 的 標題")), Value::Text(paper(i, version)), Value::Vector(pvec(i * 3 + version)), Value::Text(format!("t{}", i % 4))],
        )
        .unwrap();
    };
    for start in (0..60u32).step_by(15) {
        db.begin().unwrap();
        for i in start..start + 15 {
            insert(i, 1);
        }
        db.commit().unwrap();
    }
    db.checkpoint().unwrap();

    // rows of every kind written again, some into the other kind; rows deleted
    let rewrite = |i: u32, to: u32, version: u32| {
        db.sql("UPDATE papers SET body = $1, emb = $2 WHERE id = $3", &[Value::Text(paper(to, version)), Value::Vector(pvec(i * 3 + version)), Value::Int(i as i64)]).unwrap();
    };
    db.begin().unwrap();
    for i in (1..60u32).step_by(9) {
        rewrite(i, i + 1, 2); // one long body for another
    }
    rewrite(8, 6, 2); // a long row becomes one that fits the leaf
    rewrite(12, 5, 2); // one that fits the leaf becomes longer than a page
    rewrite(43, 44, 2); // one longer than a page becomes shorter than one
    db.commit().unwrap();
    run("DELETE FROM papers WHERE id % 11 = 7");
    run("UPDATE papers SET body = NULL WHERE id = 20");
    // the index of the notes built again and switched: generation 2 serves, 1 is dropped
    run("ALTER RETRIEVAL INDEX notes_ri REBUILD");
    db.embed_pending().unwrap();
    run("ALTER RETRIEVAL INDEX notes_ri SWITCH");
    run("ALTER RETRIEVAL INDEX notes_ri DROP GENERATION 1");
    db.checkpoint().unwrap();

    // from here on the commits are in the log when the file is left without a checkpoint
    db.begin().unwrap();
    db.put_document(DocumentInput {
        doc_id: "doc05".into(),
        version: 2,
        tenant: "t1".into(),
        acl: vec!["g1".into(), "g2".into()],
        attrs: vec![("year".into(), AttrValue::Int(2099)), ("source".into(), AttrValue::Text("new".into()))],
        chunks: vec![ChunkInput { ordinal: 0, text: "更新 後 的 內容".into(), vector: vec8(500) }],
    })
    .unwrap();
    db.delete_document("doc06").unwrap();
    db.grant("doc07", "g9").unwrap();
    db.commit().unwrap();
    db.set_fusion_profile(Some(r#"{"bias": -0.4, "slope": -5, "pivot": 0.7}"#)).unwrap();
    run("UPDATE notes SET n = 99 WHERE id = 7; DELETE FROM notes WHERE id >= 290; UPDATE notes SET body = '颱風 過後 的 補課 安排' WHERE id IN (15, 16); INSERT INTO notes VALUES (5000, 'c9', '升級 前 最後 一 筆 颱風', 1)");
    db.begin().unwrap();
    for i in (2..60u32).step_by(13) {
        if i % 11 != 7 {
            rewrite(i, i + 3, 3);
        }
    }
    insert(500, 1);
    insert(499, 1); // longer than a page
    db.commit().unwrap();
    run("DELETE FROM papers WHERE id IN (4, 41, 50)");
    // a second generation of the papers' index, left while it is being filled
    run("ALTER RETRIEVAL INDEX papers_ri REBUILD");
    db.embed_step().unwrap();

    let rows = |sql: &str, params: &[Value]| db.sql(sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows;
    let st = db.status();
    println!("{} csn {} documents {} chunks {}", path.file_name().unwrap().to_string_lossy(), st.csn, st.documents, st.chunks);
    println!("  generations {:?}", db.retrieval_status().iter().map(|s| (s.name.clone(), s.generation, s.role, s.documents, s.chunks)).collect::<Vec<_>>());
    println!("  notes {:?}", rows("SELECT count(*), sum(n) FROM notes", &[]));
    println!("  notes 颱風 c1 {:?}", rows("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE cat = 'c1' LIMIT 5000) x", &[]));
    println!("  notes top {:?}", rows("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3", &[]));
    println!("  papers {:?}", rows("SELECT count(*), sum(length(body)), max(length(body)), count(body) FROM papers", &[]));
    println!("  papers digest {:#018x}", digest(&db));
    println!("  papers text {:?}", rows("SELECT id, score FROM retrieve(papers_ri, text => '颱風 w17 詞5') LIMIT 4", &[]));
    println!("  papers text t2 {:?}", rows("SELECT count(*) FROM (SELECT id FROM retrieve(papers_ri, text => '補課 x7') WHERE tag = 't2' LIMIT 5000) x", &[]));
    println!("  papers vector {:?}", rows("SELECT id, score FROM retrieve(papers_ri, vector => $1) LIMIT 4", &[Value::Vector(pvec(77))]));
    println!("  papers hybrid {:?}", rows("SELECT id FROM retrieve(papers_ri, text => '所得稅 w123', vector => $1) LIMIT 5", &[Value::Vector(pvec(9))]));
    println!("  papers by tag {:?}", rows("SELECT tag, count(*), sum(length(body)) FROM papers GROUP BY tag ORDER BY tag", &[]));
    println!("  paper 499 {:?}", rows("SELECT length(body), substr(body, 1, 12) FROM papers WHERE id = 499", &[]));
    println!("  kinds {:?}", rows("SELECT count(*) FROM papers WHERE length(body) < 400", &[]));
    db.check().unwrap();
    if mode == "log" {
        std::process::exit(0); // without a checkpoint: the last commits stay in the log
    }
    db.checkpoint().unwrap();
    drop(db);
}

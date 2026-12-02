//! Retrieval indexes over tables (milestone E8): `CREATE RETRIEVAL INDEX ... ON table` makes
//! the table's rows searchable by text and by vector in the transaction that writes them. The
//! chunks, postings and vectors are derived by the engine; conditions on the table's columns
//! apply before the top k; vectors come from a column, from a registered model inside the
//! commit, or from the model afterwards while the row is already found by its text.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use qsql_core::*;

const DIM: usize = 16;

/// A model for tests: character pairs hashed into DIM buckets, so texts sharing words are
/// near each other. It counts what it is asked, and can be made to fail for everything
/// (`down`) or for texts holding a marker (`poison`).
#[derive(Default)]
struct Toy {
    calls: AtomicUsize,
    texts: AtomicUsize,
    down: AtomicBool,
    poison: Mutex<Option<String>>,
}

fn toy_vector(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    for w in chars.windows(2) {
        v[(w[0] as usize * 31 + w[1] as usize) % DIM] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / norm).collect()
}

impl Embedder for Toy {
    fn dim(&self) -> usize {
        DIM
    }

    fn embed(&self, texts: &[String], _query: bool) -> std::result::Result<Vec<Vec<f32>>, String> {
        self.calls.fetch_add(1, SeqCst);
        if self.down.load(SeqCst) {
            return Err("connection refused".into());
        }
        if let Some(p) = &*self.poison.lock().unwrap() {
            if texts.iter().any(|t| t.contains(p.as_str())) {
                return Err(format!("cannot embed a text holding {p}"));
            }
        }
        self.texts.fetch_add(texts.len(), SeqCst);
        Ok(texts.iter().map(|t| toy_vector(t)).collect())
    }
}

fn schema() -> Schema {
    Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }
}

fn manual() -> Options {
    Options { manual_embedding: true, ..Options::default() }
}

fn rows(db: &Database, sql: &str, params: &[Value]) -> Vec<Vec<Value>> {
    match db.sql(sql, params) {
        Ok(mut r) => r.pop().unwrap().rows,
        Err(e) => panic!("{sql}: {e}"),
    }
}

fn ints(db: &Database, sql: &str, params: &[Value]) -> Vec<i64> {
    rows(db, sql, params).iter().map(|r| if let Value::Int(i) = r[0] { i } else { panic!("{sql}: {:?}", r[0]) }).collect()
}

fn texts(db: &Database, sql: &str, params: &[Value]) -> Vec<String> {
    rows(db, sql, params).iter().map(|r| if let Value::Text(t) = &r[0] { t.clone() } else { panic!("{sql}: {:?}", r[0]) }).collect()
}

fn error(db: &Database, sql: &str, params: &[Value]) -> String {
    match db.sql(sql, params) {
        Ok(r) => panic!("{sql}: expected an error, got {:?}", r.last().map(|x| &x.rows)),
        Err(e) => e.to_string(),
    }
}

fn status(db: &Database, name: &str) -> RetrievalStatus {
    db.retrieval_status().into_iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no retrieval index {name}"))
}

fn eligible(db: &Database, sql: &str, params: &[Value]) -> usize {
    db.sql(sql, params).unwrap().pop().unwrap().eligible.unwrap()
}

fn articles(db: &Database) {
    db.sql(
        "CREATE TABLE articles (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT NOT NULL, year INTEGER NOT NULL, price REAL, version INTEGER DEFAULT 1, author INTEGER, groups JSON, org TEXT); \
         CREATE TABLE authors (id INTEGER PRIMARY KEY, country TEXT); INSERT INTO authors VALUES (1, 'TW'), (2, 'JP')",
        &[],
    )
    .unwrap();
    let insert = "INSERT INTO articles (id, title, body, dept, year, price, author, groups, org) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";
    let row = |id: i64, title: &str, body: &str, dept: &str, year: i64, price: f64, author: i64, groups: Value, org: &str| {
        db.sql(insert, &[Value::Int(id), Value::Text(title.into()), Value::Text(body.into()), Value::Text(dept.into()), Value::Int(year), Value::Float(price), Value::Int(author), groups, Value::Text(org.into())]).unwrap();
    };
    row(1, "颱風假規定", "颱風來襲時，停班停課的標準由地方政府公告。", "hr", 2023, 10.0, 1, Value::Json(serde_json::json!(["staff"])), "a");
    row(2, "所得稅申報", "所得稅申報期限為每年五月，逾期將加徵滯納金。", "finance", 2024, 250.0, 2, Value::Json(serde_json::json!(["finance", "staff"])), "a");
    row(3, "颱風災害補助", "颱風造成的災害損失可以申請補助。", "finance", 2022, 80.0, 2, Value::Null, "b");
}

#[test]
fn a_table_is_searchable_by_text_in_the_transaction_that_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    let db = Database::create(&path, schema()).unwrap();
    // rows written before the index exists are indexed when it is created
    articles(&db);
    db.sql("CREATE RETRIEVAL INDEX art ON articles (title, body) FILTER (dept, year) TENANT org ACL groups", &[]).unwrap();
    let created = db.status().csn as i64;
    let typhoon = "SELECT id FROM retrieve(art, text => '颱風') ORDER BY id";
    assert_eq!(ints(&db, typhoon, &[]), [1, 3]);
    let st = status(&db, "art");
    assert_eq!((st.table.as_str(), st.documents, st.chunks, st.vectors, st.pending, st.failed), ("articles", 3, 3, "none", 0, 0));

    // the table's columns come back with the ranking; a chunk is the text columns joined
    let r = rows(&db, "SELECT rank, title, year, text, ordinal, pending FROM retrieve(art, text => '所得稅 滯納金')", &[]);
    assert_eq!(r, vec![vec![Value::Int(1), Value::Text("所得稅申報".into()), Value::Int(2024), Value::Text("所得稅申報\n所得稅申報期限為每年五月，逾期將加徵滯納金。".into()), Value::Int(0), Value::Bool(false)]]);
    // * is the table's row and the score; a table column named like a retrieval column is
    // reached through the table's name
    let star = db.sql("SELECT * FROM retrieve(art, text => '所得稅')", &[]).unwrap().pop().unwrap();
    assert_eq!(star.columns, ["id", "title", "body", "dept", "year", "price", "version", "author", "groups", "org", "score"]);
    assert_eq!(star.rows[0][6], Value::Int(1), "articles.version, not the retrieval's version");
    assert_eq!(rows(&db, "SELECT version, articles.version FROM retrieve(art, text => '所得稅')", &[]), vec![vec![Value::Int(created), Value::Int(1)]]);

    // conditions on the table's columns restrict the candidates before the top k: FILTER
    // columns and the tenant column as a column filter, any other column by reading the table
    let filtered = "SELECT id FROM retrieve(art, text => '颱風') WHERE dept = 'finance' AND year >= 2020";
    assert_eq!(ints(&db, filtered, &[]), [3]);
    assert_eq!(eligible(&db, filtered, &[]), 2);
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風') WHERE org = 'b'", &[]), [3]);
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風') WHERE tenant = 'a'", &[]), [1]);
    let cheap = "SELECT id FROM retrieve(art, text => '颱風 所得稅') WHERE price < 100 ORDER BY id";
    assert_eq!(ints(&db, cheap, &[]), [1, 3]);
    assert_eq!(eligible(&db, cheap, &[]), 2);
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風 所得稅') WHERE id IN (2, 3) AND title LIKE '%颱風%'", &[]), [3]);
    let steps = texts(&db, "EXPLAIN SELECT id FROM retrieve(art, text => '颱風') WHERE price < 100", &[]);
    assert!(steps[0].contains("BM25"), "{steps:?}");
    // ... and so does an inner join through a column of the table
    let joined = "SELECT r.id, a.country FROM retrieve(art, text => '颱風 所得稅') r JOIN authors a ON a.id = r.author WHERE a.country = 'JP' ORDER BY r.id";
    assert_eq!(rows(&db, joined, &[]), vec![vec![Value::Int(2), Value::Text("JP".into())], vec![Value::Int(3), Value::Text("JP".into())]]);
    assert_eq!(eligible(&db, joined, &[]), 2);
    // k rows whenever k rows qualify: the best overall does not qualify here
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風 假 規定 停班') WHERE price > 50 LIMIT 1", &[]), [3]);
    assert!(error(&db, "SELECT id FROM retrieve(art, text => '颱風') WHERE length(text) > year", &[]).contains("before the top k"));
    assert!(error(&db, "SELECT id FROM retrieve(art, vector => $1)", &[Value::Vector(vec![0.0; 4])]).contains("no vectors"));

    // who may see a row is a column of the row
    db.sql("SET MEMBERSHIP 'amy' GROUPS ('finance')", &[]).unwrap();
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風 所得稅') AS PRINCIPAL 'amy'", &[]), [2]);
    assert!(ints(&db, "SELECT id FROM retrieve(art, text => '颱風') AS PRINCIPAL 'nobody'", &[]).is_empty());

    // a transaction: nobody finds its rows before it commits, nothing remains if it rolls back
    for commit in [false, true] {
        db.sql("BEGIN", &[]).unwrap();
        db.sql("INSERT INTO articles (id, title, body, dept, year) VALUES (4, '颱風警報', '海上颱風警報發布', 'hr', 2025)", &[]).unwrap();
        db.sql("UPDATE articles SET body = '已改寫：地震演習' WHERE id = 1", &[]).unwrap();
        db.sql("DELETE FROM articles WHERE id = 3", &[]).unwrap();
        assert_eq!(ints(&db, typhoon, &[]), [1, 3], "the committed index");
        db.sql(if commit { "COMMIT" } else { "ROLLBACK" }, &[]).unwrap();
        // row 1 still has 颱風 in its title; row 3 is gone, row 4 is there
        assert_eq!(ints(&db, typhoon, &[]), if commit { vec![1, 4] } else { vec![1, 3] });
    }
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '地震')", &[]), [1]);
    assert!(ints(&db, "SELECT id FROM retrieve(art, text => '停班停課')", &[]).is_empty(), "the old text of row 1");
    assert_eq!(status(&db, "art").chunks, 3);

    // a change the index does not read leaves the row's document alone; one it reads rewrites it
    let version = |db: &Database| ints(db, "SELECT version FROM retrieve(art, text => '所得稅')", &[])[0];
    let before = version(&db);
    db.sql("UPDATE articles SET price = 5, author = 1 WHERE id = 2", &[]).unwrap();
    assert_eq!(version(&db), before);
    // a FILTER column or who may see the row: changed in place, the chunks are not derived again
    db.sql("UPDATE articles SET year = 2030, groups = $1 WHERE id = 2", &[Value::Json(serde_json::json!(["board"]))]).unwrap();
    assert_eq!(version(&db), before);
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') WHERE year = 2030", &[]), [2]);
    assert!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') WHERE year = 2024", &[]).is_empty());
    assert!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') AS PRINCIPAL 'amy'", &[]).is_empty(), "amy is in finance, the row is now the board's");
    db.sql("UPDATE articles SET groups = $1 WHERE id = 2", &[Value::Json(serde_json::json!(["finance", "staff"]))]).unwrap();
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') AS PRINCIPAL 'amy'", &[]), [2]);
    // the tenant decides the statistics a chunk is scored with: that rewrites the document
    db.sql("UPDATE articles SET org = 'c' WHERE id = 2", &[]).unwrap();
    assert!(version(&db) > before);
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') WHERE tenant = 'c'", &[]), [2]);

    // why a row is not in the answer
    let chunk = texts(&db, "SELECT chunk_id FROM retrieve(art, text => '所得稅')", &[]).remove(0);
    let why = rows(&db, &format!("WHY NOT '{chunk}' SELECT id FROM retrieve(art, text => '所得稅') WHERE dept = 'hr'"), &[]);
    assert_eq!(why[0][0], Value::Text("FILTER".into()));
    // ... also asked by the row's key; a row that is not there is like a chunk that is not
    let by_key = |sql: &str| rows(&db, sql, &[])[0][0].clone();
    assert_eq!(by_key("WHY NOT ROW (2) SELECT id FROM retrieve(art, text => '所得稅') WHERE dept = 'hr'"), Value::Text("FILTER".into()));
    assert_eq!(by_key("WHY NOT ROW (2) SELECT id FROM retrieve(art, text => '所得稅')"), Value::Text("RETURNED".into()));
    assert_eq!(by_key("WHY NOT ROW (2) SELECT id FROM retrieve(art, text => '所得稅') AS PRINCIPAL 'nobody'"), Value::Text("NOT_VISIBLE".into()));
    assert_eq!(by_key("WHY NOT ROW (77) SELECT id FROM retrieve(art, text => '所得稅')"), Value::Text("NOT_VISIBLE".into()));
    assert_eq!(by_key("WHY NOT ROW (2) CHUNK 5 SELECT id FROM retrieve(art, text => '所得稅')"), Value::Text("NOT_VISIBLE".into()));

    // a FILTER column needs a value in every row; the statement that breaks this fails whole
    db.sql("CREATE TABLE loose (id INTEGER PRIMARY KEY, body TEXT, tag TEXT); CREATE RETRIEVAL INDEX loose_ri ON loose (body) FILTER (tag)", &[]).unwrap();
    assert!(error(&db, "INSERT INTO loose VALUES (1, 'x', NULL)", &[]).contains("FILTER column tag is NULL"));
    assert!(rows(&db, "SELECT id FROM loose", &[]).is_empty() && !db.in_transaction());
    assert!(error(&db, "CREATE RETRIEVAL INDEX bad ON articles (year)", &[]).contains("TEXT"));
    assert!(error(&db, "CREATE RETRIEVAL INDEX art ON articles (title)", &[]).contains("already exists"));
    assert!(error(&db, "SELECT id FROM retrieve(nope, text => 'x')", &[]).contains("no such retrieval index"));
    db.check().unwrap();
    drop(db);

    // everything is in the file; under a memory budget too
    for budget in [None, Some(16 << 20)] {
        let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
        assert_eq!(ints(&db, typhoon, &[]), [1, 4], "budget {budget:?}");
        assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '所得稅') WHERE year = 2030 AS PRINCIPAL 'amy'", &[]), [2]);
        db.check().unwrap();
    }
    let db = Database::open(&path).unwrap();
    // a column added later is there for every row; the index goes with DROP, and with its table
    db.sql("ALTER TABLE articles ADD COLUMN lang TEXT DEFAULT 'zh'", &[]).unwrap();
    assert_eq!(rows(&db, "SELECT id, lang FROM retrieve(art, text => '地震')", &[]), vec![vec![Value::Int(1), Value::Text("zh".into())]]);
    db.sql("DROP RETRIEVAL INDEX art", &[]).unwrap();
    assert!(error(&db, typhoon, &[]).contains("no such retrieval index"));
    db.sql("CREATE RETRIEVAL INDEX art ON articles (body) CHUNK 8 OVERLAP 2", &[]).unwrap();
    assert!(status(&db, "art").chunks > 3, "bodies cut into pieces of 8 characters");
    assert_eq!(ints(&db, "SELECT id FROM retrieve(art, text => '海上颱風警報發布') LIMIT 1", &[]), [4]);
    db.sql("DROP TABLE articles; DROP TABLE loose", &[]).unwrap();
    assert!(db.retrieval_status().is_empty());
    db.sql("CHECKPOINT", &[]).unwrap();
    db.check().unwrap();
}

#[test]
fn conditions_on_the_table_read_it_through_its_key_or_an_index() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("t.qsql"), schema()).unwrap();
    db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, author INTEGER, tag TEXT); CREATE INDEX notes_author ON notes (author); CREATE TABLE authors (id INTEGER PRIMARY KEY, team TEXT)", &[]).unwrap();
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..400i64 {
        db.sql("INSERT INTO notes VALUES ($1, $2, $3, $4)", &[Value::Int(i), Value::Text(format!("第{i}則筆記：颱風動態")), Value::Int(i % 40), Value::Text(format!("t{}", i % 7))]).unwrap();
    }
    for a in 0..40i64 {
        db.sql("INSERT INTO authors VALUES ($1, $2)", &[Value::Int(a), Value::Text(format!("team{}", a % 8))]).unwrap();
    }
    db.sql("COMMIT; CREATE RETRIEVAL INDEX notes_ri ON notes (body)", &[]).unwrap();
    let steps = |sql: &str| format!("{:?}", rows(&db, &format!("EXPLAIN {sql}"), &[])[0][4]);
    let sorted = |sql: &str| {
        let mut v = ints(&db, sql, &[]);
        v.sort_unstable();
        v
    };
    // a range of the primary key: only those rows are read, the other condition row by row
    let by_key = "SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE id BETWEEN 100 AND 119 AND tag <> 't0' LIMIT 100";
    let want: Vec<i64> = (100..120).filter(|i| i % 7 != 0).collect();
    assert_eq!(sorted(by_key), want);
    assert_eq!(eligible(&db, by_key, &[]), want.len());
    assert!(steps(by_key).contains(&format!("{} of 20 row(s) of notes read by", want.len())), "{}", steps(by_key));
    // an equality on an indexed column
    let by_index = "SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE author = 7 LIMIT 100";
    assert_eq!(sorted(by_index), (0..10).map(|k| 7 + 40 * k).collect::<Vec<i64>>());
    assert!(steps(by_index).contains("10 of 10 row(s) of notes read by"), "{}", steps(by_index));
    // a join through an indexed column: one lookup per joined value
    let joined = "SELECT r.id FROM retrieve(notes_ri, text => '颱風') r JOIN authors a ON a.id = r.author WHERE a.team = 'team3' LIMIT 100";
    assert_eq!(sorted(joined), (0..400).filter(|i| (i % 40) % 8 == 3).collect::<Vec<i64>>());
    assert!(steps(joined).contains("50 of 50 row(s) of notes read by 5 lookup(s) through notes_author"), "{}", steps(joined));
    // nothing fits: the table is read once
    let whole = "SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE tag = 't3' LIMIT 100";
    assert_eq!(sorted(whole).len(), 57);
    assert!(steps(whole).contains("57 of 400 row(s) of notes read whole"), "{}", steps(whole));
    // inside a transaction the committed rows decide, like the committed index
    db.sql("BEGIN; UPDATE notes SET author = 7 WHERE id = 0; DELETE FROM notes WHERE id = 47", &[]).unwrap();
    assert_eq!(sorted(by_index), (0..10).map(|k| 7 + 40 * k).collect::<Vec<i64>>());
    db.sql("COMMIT", &[]).unwrap();
    assert_eq!(sorted(by_index), [0, 7, 87, 127, 167, 207, 247, 287, 327, 367]);
}

fn long_body(i: usize) -> String {
    let topics = ["颱風來襲時停班停課的標準由地方政府公告", "所得稅申報期限為每年五月逾期加徵滯納金", "勞工加班費依照平日每小時工資額加給", "健保費的負擔比例依投保身分而不同"];
    (0..4).map(|k| format!("第{i}篇第{k}段：{}。", topics[(i + k) % 4])).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_registered_model_embeds_rows_in_their_commit_and_queries_by_their_text() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("t.qsql"), schema()).unwrap();
    let toy = Arc::new(Toy::default());
    db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT NOT NULL DEFAULT 'x')", &[]).unwrap();
    // without the model the rows could not be embedded in their transaction
    assert!(error(&db, "CREATE RETRIEVAL INDEX notes_ri ON notes (body) EMBED WITH 'toy' DIMENSION 16", &[]).contains("not registered"));
    db.register_embedder("toy", toy.clone());
    assert!(error(&db, "CREATE RETRIEVAL INDEX notes_ri ON notes (body) EMBED WITH 'toy' DIMENSION 7", &[]).contains("returns 16"));
    db.sql("CREATE RETRIEVAL INDEX notes_ri ON notes (body) CHUNK 30 OVERLAP 6 EMBED WITH 'toy' FILTER (tag)", &[]).unwrap();
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..12 {
        db.sql("INSERT INTO notes (id, body) VALUES ($1, $2)", &[Value::Int(i), Value::Text(long_body(i as usize))]).unwrap();
    }
    assert_eq!(toy.calls.load(SeqCst), 0, "the model is asked at commit, for the whole transaction");
    db.sql("COMMIT", &[]).unwrap();
    let st = status(&db, "notes_ri");
    assert!(st.chunks > 12 * 3, "{} chunks", st.chunks);
    assert_eq!((st.current, st.pending, st.failed, st.vectors, st.model_registered), (st.chunks as u64, 0, 0, "model", true));
    assert_eq!(toy.texts.load(SeqCst), st.chunks);
    assert!(toy.calls.load(SeqCst) <= st.chunks.div_ceil(64), "batches, not one call per chunk");

    // a text alone: the model embeds it and both channels answer
    let out = db.sql("SELECT id, ordinal, score, pending, details FROM retrieve(notes_ri, text => '加班費 每小時工資') LIMIT 5", &[]).unwrap().pop().unwrap();
    assert_eq!(out.plan.as_ref().unwrap().method, "hybrid");
    assert_eq!(out.rows.len(), 5);
    assert!(out.rows.iter().all(|r| r[3] == Value::Bool(false)));
    let top = rows(&db, "SELECT text FROM retrieve(notes_ri, text => '加班費 每小時工資') LIMIT 1", &[]);
    assert!(matches!(&top[0][0], Value::Text(t) if t.contains("加班費")), "{top:?}");
    // a vector of one's own must say which model it is from
    let v = Value::Vector(toy_vector("健保費的負擔比例"));
    assert!(error(&db, "SELECT id FROM retrieve(notes_ri, vector => $1)", std::slice::from_ref(&v)).contains("model => 'toy'"));
    assert!(error(&db, "SELECT id FROM retrieve(notes_ri, vector => $1, model => 'other')", std::slice::from_ref(&v)).contains("cannot be compared"));
    let dense = db.sql("SELECT text FROM retrieve(notes_ri, vector => $1, model => 'toy') LIMIT 1", std::slice::from_ref(&v)).unwrap().pop().unwrap();
    assert_eq!(dense.plan.as_ref().unwrap().method, "exact");
    assert!(matches!(&dense.rows[0][0], Value::Text(t) if t.contains("健保費")));

    // what did not change is not embedded again: a column the text does not come from ...
    let asked = toy.texts.load(SeqCst);
    db.sql("UPDATE notes SET tag = 'y' WHERE id < 6", &[]).unwrap();
    assert_eq!(toy.texts.load(SeqCst), asked);
    assert_eq!(rows(&db, "SELECT DISTINCT id FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE tag = 'y' LIMIT 50) x", &[]).len(), 6);
    // ... and the chunks of a rewritten row whose text stayed the same
    let chunks_of_3 = rows(&db, "SELECT count(*) FROM (SELECT ordinal FROM retrieve(notes_ri, text => '第3篇') WHERE id = 3 LIMIT 50) x", &[]);
    db.sql("UPDATE notes SET body = body || $1 WHERE id = 3", &[Value::Text("\n新增的最後一段：地震演習的注意事項。".into())]).unwrap();
    let new = toy.texts.load(SeqCst) - asked;
    assert!(new >= 1 && (new as i64) < if let Value::Int(n) = chunks_of_3[0][0] { n } else { 0 }, "{new} chunks embedded of {chunks_of_3:?}");
    assert_eq!(ints(&db, "SELECT id FROM retrieve(notes_ri, text => '地震演習', mode => 'lexical') LIMIT 1", &[]), [3]);

    // the model is down: a statement that commits by itself fails and writes nothing ...
    toy.down.store(true, SeqCst);
    let e = error(&db, "INSERT INTO notes (id, body) VALUES (100, '全新的一列，需要模型')", &[]);
    assert!(e.contains("connection refused"), "{e}");
    assert!(!db.in_transaction());
    assert!(rows(&db, "SELECT id FROM notes WHERE id = 100", &[]).is_empty());
    // ... and a transaction stays open at COMMIT, to be committed when the model is back
    db.sql("BEGIN; INSERT INTO notes (id, body) VALUES (101, '交易裡的一列，討論地熱發電')", &[]).unwrap();
    assert!(error(&db, "COMMIT", &[]).contains("still open"));
    assert!(db.in_transaction());
    toy.down.store(false, SeqCst);
    db.sql("COMMIT", &[]).unwrap();
    assert_eq!(ints(&db, "SELECT id FROM retrieve(notes_ri, text => '地熱發電') LIMIT 1", &[]), [101]);
    // a query whose text the model cannot embed fails by name, a lexical one still answers
    toy.down.store(true, SeqCst);
    assert!(error(&db, "SELECT id FROM retrieve(notes_ri, text => '沒問過的查詢') LIMIT 1", &[]).contains("failed on the query text"));
    assert_eq!(ints(&db, "SELECT id FROM retrieve(notes_ri, text => '地熱發電', mode => 'lexical') LIMIT 1", &[]), [101]);
    toy.down.store(false, SeqCst);
    let st = status(&db, "notes_ri");
    assert_eq!((st.current, st.pending), (st.chunks as u64, 0));
    db.check().unwrap();

    // a fusion profile belongs to one index (one model)
    db.sql("SET FUSION PROFILE '{\"bias\": 0.2, \"slope\": -3, \"pivot\": 0.6}' ON notes_ri", &[]).unwrap();
    assert!(status(&db, "notes_ri").fusion_profile.is_some() && db.fusion_profile().is_none());
    let cal = db.sql("SELECT id FROM retrieve(notes_ri, text => '加班費', fusion => calibrated) LIMIT 3", &[]).unwrap().pop().unwrap();
    assert_eq!(cal.plan.unwrap().reason, "calibrated");
}

#[test]
fn an_asynchronous_model_leaves_rows_findable_by_text_until_their_vectors_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    let toy = Arc::new(Toy::default());
    let pending = "SELECT id, pending FROM retrieve(docs_ri, text => '颱風') ORDER BY id";
    {
        // the index can be declared before the model is there: its rows wait
        let db = Database::create_with(&path, schema(), manual()).unwrap();
        db.sql("CREATE TABLE docs (id TEXT PRIMARY KEY, body TEXT); CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy' DIMENSION 16 ASYNC", &[]).unwrap();
        for i in 0..5 {
            db.sql("INSERT INTO docs VALUES ($1, $2)", &[Value::Text(format!("d{i}")), Value::Text(format!("第{i}份文件：颱風假與停班停課"))]).unwrap();
        }
        let st = status(&db, "docs_ri");
        assert_eq!((st.current, st.pending, st.failed, st.vectors, st.model_registered), (0, 5, 0, "model (async)", false));
        // found by text at once, and said to be without a vector; without the model a text
        // alone cannot be embedded, so the caller chooses
        assert!(error(&db, "SELECT id FROM retrieve(docs_ri, text => '颱風')", &[]).contains("not registered"));
        assert_eq!(rows(&db, "SELECT id, pending FROM retrieve(docs_ri, text => '颱風', mode => 'lexical') ORDER BY id", &[]).len(), 5);
        assert_eq!(db.embed_pending().unwrap().embedded, 0, "no model, nothing to do");
        db.sql("CHECKPOINT", &[]).unwrap();
        db.sql("INSERT INTO docs VALUES ('d5', '第5份文件：所得稅申報')", &[]).unwrap();
    }
    // what waits is in the file: five in the checkpoint, one in the log
    let db = Database::open_with(&path, manual()).unwrap();
    assert_eq!(status(&db, "docs_ri").pending, 6);
    db.register_embedder("toy", toy.clone());
    let r = rows(&db, pending, &[]);
    assert_eq!(r.len(), 5);
    assert!(r.iter().all(|x| x[1] == Value::Bool(true)), "{r:?}");
    let own = Value::Vector(toy_vector("第2份文件：颱風假與停班停課"));
    assert!(rows(&db, "SELECT id FROM retrieve(docs_ri, vector => $1, model => 'toy')", std::slice::from_ref(&own)).is_empty(), "nothing has a vector yet");
    assert!(rows(&db, "SELECT embeddings('docs_ri')", &[]).iter().all(|x| x[1] == Value::Text("pending".into()) && x[2] == Value::Text("toy".into())));
    let chunk = texts(&db, "SELECT chunk_id FROM retrieve(docs_ri, text => '第2份文件', mode => 'lexical') WHERE id = 'd2'", &[]).remove(0);
    let why = rows(&db, &format!("WHY NOT '{chunk}' SELECT id FROM retrieve(docs_ri, vector => $1, model => 'toy')"), std::slice::from_ref(&own));
    assert_eq!(why[0][0], Value::Text("NO_VECTOR".into()), "{why:?}");

    let p = db.embed_pending().unwrap();
    assert_eq!((p.embedded, p.failed, p.waiting, p.outage), (6, 0, 0, false));
    assert!(rows(&db, pending, &[]).iter().all(|x| x[1] == Value::Bool(false)));
    assert_eq!(texts(&db, "SELECT id FROM retrieve(docs_ri, vector => $1, model => 'toy') LIMIT 1", std::slice::from_ref(&own)), ["d2"]);
    let st = status(&db, "docs_ri");
    assert_eq!((st.current, st.pending, st.failed), (6, 0, 0));

    // a text the model cannot embed is marked as failed while the others get their vectors;
    // it stays findable by its text
    *toy.poison.lock().unwrap() = Some("壞".into());
    db.sql("INSERT INTO docs VALUES ('ok1', '颱風動態一'), ('bad', '颱風動態：壞掉的字元'), ('ok2', '颱風動態二')", &[]).unwrap();
    let p = db.embed_pending().unwrap();
    assert_eq!((p.embedded, p.failed, p.waiting, p.outage), (2, 1, 0, false));
    let st = status(&db, "docs_ri");
    assert_eq!((st.current, st.pending, st.failed), (8, 0, 1));
    assert!(st.last_error.as_deref().is_some_and(|e| e.contains("壞")), "{:?}", st.last_error);
    assert!(rows(&db, pending, &[]).contains(&vec![Value::Text("bad".into()), Value::Bool(true)]));
    assert!(rows(&db, "SELECT embeddings('docs_ri')", &[]).iter().any(|x| x[1] == Value::Text("failed".into())));
    assert_eq!(db.embed_pending().unwrap().embedded, 0, "a failed chunk is not tried again by itself");
    // once the cause is gone, REFRESH lets it try again
    *toy.poison.lock().unwrap() = None;
    db.sql("REFRESH RETRIEVAL INDEX docs_ri", &[]).unwrap();
    assert_eq!(status(&db, "docs_ri").pending, 1);
    assert_eq!(db.embed_pending().unwrap().embedded, 1);
    assert_eq!(status(&db, "docs_ri").failed, 0);

    // a model that fails for everything looks unreachable: nothing is marked, the rows wait
    toy.down.store(true, SeqCst);
    db.sql("INSERT INTO docs VALUES ('late1', '地震速報一'), ('late2', '地震速報二')", &[]).unwrap();
    let p = db.embed_pending().unwrap();
    assert_eq!((p.embedded, p.failed, p.outage), (0, 0, true));
    let st = status(&db, "docs_ri");
    assert_eq!((st.pending, st.failed), (2, 0));
    assert!(st.last_error.as_deref().is_some_and(|e| e.contains("connection refused")));
    // meanwhile a waiting row is rewritten and another deleted: only what is live is embedded
    db.sql("UPDATE docs SET body = '地震速報一（更正）' WHERE id = 'late1'; DELETE FROM docs WHERE id = 'late2'", &[]).unwrap();
    toy.down.store(false, SeqCst);
    let p = db.embed_pending().unwrap();
    assert_eq!((p.embedded, p.waiting), (1, 0));
    let st = status(&db, "docs_ri");
    assert_eq!((st.chunks, st.current, st.pending, st.failed, st.last_error), (10, 10, 0, 0, None));
    db.check().unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(status(&db, "docs_ri").current, 10);
    db.check().unwrap();
}

#[test]
fn waiting_chunks_are_embedded_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("t.qsql"), schema()).unwrap();
    let toy = Arc::new(Toy::default());
    db.register_embedder("toy", toy.clone());
    db.sql("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT); CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy' ASYNC", &[]).unwrap();
    db.sql("BEGIN", &[]).unwrap();
    for i in 0..300 {
        db.sql("INSERT INTO docs VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("第{i}份文件：{}", long_body(i as usize)))]).unwrap();
    }
    db.sql("COMMIT", &[]).unwrap();
    // the commit did not wait for the model; the rows are found by text meanwhile
    assert_eq!(ints(&db, "SELECT count(*) FROM (SELECT id FROM retrieve(docs_ri, text => '第7份文件', mode => 'lexical') LIMIT 5) x", &[]), [5]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while status(&db, "docs_ri").pending > 0 {
        assert!(std::time::Instant::now() < deadline, "the background thread did not embed: {:?}", status(&db, "docs_ri"));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let st = status(&db, "docs_ri");
    assert_eq!((st.current, st.failed), (st.chunks as u64, 0));
    assert!(toy.calls.load(SeqCst) >= st.chunks / 64);
    // and writes go on while it works
    db.sql("INSERT INTO docs VALUES (1000, '最後一份：地熱發電')", &[]).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while status(&db, "docs_ri").pending > 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(ints(&db, "SELECT id FROM retrieve(docs_ri, text => '地熱發電') LIMIT 1", &[]), [1000]);
    db.check().unwrap();
}

#[test]
fn rows_may_bring_their_own_vectors() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("t.qsql"), schema()).unwrap();
    db.sql("CREATE TABLE sources (name TEXT PRIMARY KEY, public BOOLEAN); INSERT INTO sources VALUES ('law', true), ('memo', false)", &[]).unwrap();
    db.sql("CREATE TABLE chunks (source TEXT, n INTEGER, body TEXT, emb VECTOR(16), PRIMARY KEY (source, n))", &[]).unwrap();
    assert!(error(&db, "CREATE RETRIEVAL INDEX c_ri ON chunks (body) CHUNK 100 VECTOR emb", &[]).contains("cannot be combined with CHUNK"));
    assert!(error(&db, "CREATE RETRIEVAL INDEX c_ri ON chunks (body) VECTOR body", &[]).contains("VECTOR(n)"));
    db.sql("CREATE RETRIEVAL INDEX c_ri ON chunks (body) VECTOR emb MODEL 'toy-v1' FILTER (source)", &[]).unwrap();
    let bodies = ["颱風假的規定", "停班停課的標準", "所得稅申報期限", "加班費的計算", "尚未算出向量的一段：颱風"];
    for (i, b) in bodies.iter().enumerate() {
        let emb = if i == 4 { Value::Null } else { Value::Vector(toy_vector(b)) };
        db.sql("INSERT INTO chunks VALUES ($1, $2, $3, $4)", &[Value::Text(if i % 2 == 0 { "law" } else { "memo" }.into()), Value::Int(i as i64), Value::Text(b.to_string()), emb]).unwrap();
    }
    let st = status(&db, "c_ri");
    assert_eq!((st.chunks, st.current, st.pending, st.vectors, st.model.as_deref()), (5, 4, 1, "column", Some("toy-v1")));
    // rows with a composite key are named by the key's bytes; the columns are what one reads
    let q = Value::Vector(toy_vector("所得稅申報期限"));
    let nearest = rows(&db, "SELECT source, n, score, doc_id FROM retrieve(c_ri, vector => $1, model => 'toy-v1') LIMIT 1", std::slice::from_ref(&q));
    assert_eq!(&nearest[0][..2], &[Value::Text("law".into()), Value::Int(2)]);
    assert!(matches!(&nearest[0][2], Value::Float(d) if d.abs() < 1e-9) && matches!(&nearest[0][3], Value::Text(n) if n.starts_with("0x")));
    assert!(error(&db, "SELECT n FROM retrieve(c_ri, vector => $1)", std::slice::from_ref(&q)).contains("model => 'toy-v1'"));
    // no model of that name is registered: a text alone is a lexical search
    let lexical = db.sql("SELECT n, pending FROM retrieve(c_ri, text => '颱風') ORDER BY n", &[]).unwrap().pop().unwrap();
    assert_eq!(lexical.plan.as_ref().unwrap().method, "bm25");
    assert_eq!(lexical.rows, vec![vec![Value::Int(0), Value::Bool(false)], vec![Value::Int(4), Value::Bool(true)]]);
    // text and vector together are fused; a join through the table's column decides before the top k
    let hybrid = "SELECT r.n FROM retrieve(c_ri, text => '颱風 標準', vector => $1, model => 'toy-v1') r JOIN sources s ON s.name = r.source WHERE s.public ORDER BY r.n";
    assert_eq!(ints(&db, hybrid, std::slice::from_ref(&q)), [0, 2, 4]);
    assert_eq!(eligible(&db, hybrid, std::slice::from_ref(&q)), 3);
    assert_eq!(ints(&db, "SELECT n FROM retrieve(c_ri, vector => $1, model => 'toy-v1') WHERE source = 'memo' ORDER BY n", std::slice::from_ref(&q)), [1, 3]);
    // the application fills the vector in later: the row is then found by it
    let late = Value::Vector(toy_vector(bodies[4]));
    db.sql("UPDATE chunks SET emb = $1 WHERE n = 4", std::slice::from_ref(&late)).unwrap();
    assert_eq!(status(&db, "c_ri").pending, 0);
    assert_eq!(ints(&db, "SELECT n FROM retrieve(c_ri, vector => $1, model => 'toy-v1') LIMIT 1", std::slice::from_ref(&late)), [4]);
    assert!(error(&db, "UPDATE chunks SET emb = $1 WHERE n = 1", &[Value::Vector(vec![f32::NAN; 16])]).contains("NaN"));
    db.check().unwrap();
}

#[test]
fn a_replica_receives_chunks_and_vectors_through_the_log_without_a_model() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("primary.qsql"), dir.path().join("replica.qsql"));
    let primary = Database::create_with(&a, schema(), Options { log_retain_bytes: 64 << 20, manual_embedding: true, ..Options::default() }).unwrap();
    let toy = Arc::new(Toy::default());
    primary.register_embedder("toy", toy.clone());
    primary.sql("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT, tag TEXT NOT NULL)", &[]).unwrap();
    primary.sql("CREATE RETRIEVAL INDEX sync_ri ON docs (body) CHUNK 30 EMBED WITH 'toy' FILTER (tag)", &[]).unwrap();
    primary.sql("INSERT INTO docs VALUES (1, $1, 'a'), (2, $2, 'b')", &[Value::Text(long_body(1)), Value::Text(long_body(2))]).unwrap();
    primary.checkpoint().unwrap();
    std::fs::copy(&a, &b).unwrap();
    let replica = Database::open_with(&b, Options { read_only: true, ..Options::default() }).unwrap();
    let follow = |replica: &Database| {
        for (csn, frame) in primary.log_since(replica.status().csn).unwrap().expect("the log is retained") {
            replica.apply_log(csn, &frame).unwrap();
        }
        assert_eq!(replica.status().csn, primary.status().csn);
    };
    // rows, an index created over them, vectors that arrive later, a failure, a retry, a drop
    primary.sql("CREATE RETRIEVAL INDEX async_ri ON docs (body) EMBED WITH 'toy' ASYNC", &[]).unwrap();
    primary.sql("INSERT INTO docs VALUES (3, $1, 'a')", &[Value::Text(long_body(3))]).unwrap();
    primary.sql("UPDATE docs SET tag = 'c' WHERE id = 1; DELETE FROM docs WHERE id = 2", &[]).unwrap();
    follow(&replica);
    assert_eq!(status(&replica, "async_ri").pending, 2);
    *toy.poison.lock().unwrap() = Some("第3篇".into());
    primary.embed_pending().unwrap();
    follow(&replica);
    assert_eq!((status(&replica, "async_ri").current, status(&replica, "async_ri").failed), (1, 1));
    *toy.poison.lock().unwrap() = None;
    primary.sql("REFRESH RETRIEVAL INDEX async_ri", &[]).unwrap();
    primary.embed_pending().unwrap();
    primary.sql("SET FUSION PROFILE '{\"bias\": 0.1, \"slope\": -2, \"pivot\": 0.5}' ON sync_ri", &[]).unwrap();
    follow(&replica);
    for name in ["sync_ri", "async_ri"] {
        let (p, r) = (status(&primary, name), status(&replica, name));
        assert_eq!((p.chunks, p.current, p.pending, p.failed), (r.chunks, r.current, r.pending, r.failed), "{name}");
        assert_eq!(p.fusion_profile, r.fusion_profile);
        assert!(!r.model_registered, "the replica has no model");
    }
    // the same answers, by vectors the replica never computed
    let v = Value::Vector(toy_vector("勞工加班費依照平日每小時工資額加給"));
    for sql in ["SELECT id, ordinal, score FROM retrieve(sync_ri, vector => $1, model => 'toy') WHERE tag = 'c' LIMIT 3", "SELECT id, score FROM retrieve(async_ri, vector => $1, model => 'toy') LIMIT 2"] {
        let (p, r) = (rows(&primary, sql, std::slice::from_ref(&v)), rows(&replica, sql, std::slice::from_ref(&v)));
        assert!(!p.is_empty() && p == r, "{sql}: {p:?} vs {r:?}");
    }
    assert!(error(&replica, "INSERT INTO docs VALUES (9, 'x', 'a')", &[]).contains("read-only"));
    primary.sql("DROP RETRIEVAL INDEX async_ri", &[]).unwrap();
    follow(&replica);
    assert_eq!(replica.retrieval_status().len(), 1);
    replica.check().unwrap();
}

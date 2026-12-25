//! The vectors of a table lie once in the file, apart from the rows and for the indexes over
//! them as well (`src/vectors.rs`): whatever is done to the rows, each keeps its own vector,
//! and an index finds it.

use std::collections::BTreeMap;
use std::sync::Arc;

use qsql_core::store::io::SimIo;
use qsql_core::sql::Session;
use qsql_core::*;

const DIM: usize = 600;

fn schema() -> Schema {
    Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn options(io: &Arc<SimIo>, budget: Option<usize>) -> Options {
    Options { io: Some(io.clone()), memory_budget: budget, ..Options::default() }
}

fn rand(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn vector(x: &mut u64) -> Vec<f32> {
    (0..DIM).map(|_| (rand(x) % 2001) as f32 / 1000.0 - 1.0).collect()
}

/// What the table holds: the text and the vector by key.
type Model = BTreeMap<i64, (String, Option<Vec<f32>>)>;

fn rows(db: &Database) -> Model {
    let r = db.sql("SELECT id, body, v FROM t ORDER BY id", &[]).unwrap().remove(0);
    let row = |r: Vec<Value>| {
        let [Value::Int(id), Value::Text(body), v] = <[Value; 3]>::try_from(r).unwrap() else { panic!("not a row of t") };
        let v = match v {
            Value::Vector(v) => Some(v),
            Value::Null => None,
            other => panic!("{other:?} for a vector"),
        };
        (id, (body, v))
    };
    r.rows.into_iter().map(row).collect()
}

fn nearest(model: &Model, q: &[f32], k: usize) -> Vec<i64> {
    let distance = |v: &[f32]| v.iter().zip(q).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>();
    let mut all: Vec<(f64, i64)> = model.iter().filter_map(|(id, (_, v))| Some((distance(v.as_ref()?), *id))).collect();
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    all.into_iter().take(k).map(|x| x.1).collect()
}

fn the_same(db: &Database, model: &Model, x: &mut u64, when: &str) {
    db.check().unwrap_or_else(|e| panic!("{when}: {e}"));
    assert!(rows(db) == *model, "{when}: the rows are not what was written");
    // half of the questions are vectors that are there
    for of_a_row in [true, false] {
        let q = match model.values().filter_map(|r| r.1.as_ref()).next_back() {
            Some(v) if of_a_row => v.clone(),
            _ => vector(x),
        };
        let r = db.sql("SELECT id FROM retrieve(t_v, vector => $1) LIMIT 5", &[Value::Vector(q.clone())]).unwrap();
        let got: Vec<i64> = r[0].rows.iter().map(|r| if let Value::Int(n) = r[0] { n } else { panic!("{r:?}") }).collect();
        assert_eq!(got, nearest(model, &q, 5), "{when}: the nearest rows");
    }
    // the text of a chunk is a piece of its row's, and it is where the row has it now
    let chunks = |sql: &str, params: &[Value]| -> Vec<(i64, String)> {
        let r = db.sql(sql, params).unwrap().remove(0);
        r.rows.into_iter().map(|r| if let [Value::Int(id), Value::Text(t)] = &r[..] { (*id, t.clone()) } else { panic!("{r:?}") }).collect()
    };
    for (id, text) in chunks("SELECT id, text FROM retrieve(t_v, vector => $1) LIMIT 500", &[Value::Vector(vector(x))]) {
        assert!(model[&id].0 == text, "{when}: the text of row {id}");
    }
    let mut seen: BTreeMap<i64, usize> = BTreeMap::new();
    for (id, text) in chunks("SELECT id, text FROM retrieve(t_x, text => '列 長 長') LIMIT 5000", &[]) {
        assert!(!text.is_empty() && model[&id].0.contains(&text), "{when}: {text:?} in row {id}");
        *seen.entry(id).or_default() += text.chars().count();
    }
    for (id, (body, _)) in model {
        assert!(seen.get(id).is_some_and(|n| *n >= body.trim().chars().filter(|c| !c.is_whitespace()).count()), "{when}: row {id} is not all in its chunks");
    }
}

#[test]
fn rows_and_indexes_keep_their_vectors_through_everything() {
    for (seed, budget) in [(1u64, None), (2, Some(4 << 20)), (3, None), (4, Some(4 << 20))] {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) + 1;
        let mut io = Arc::new(SimIo::new());
        let mut db = Database::create_with("v", schema(), options(&io, budget)).unwrap();
        db.sql(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT NOT NULL, n INTEGER, v VECTOR({DIM}))"), &[]).unwrap();
        db.sql("CREATE RETRIEVAL INDEX t_v ON t (body) VECTOR v; CREATE RETRIEVAL INDEX t_x ON t (body) CHUNK 60 OVERLAP 8", &[]).unwrap();
        let mut model = Model::new();
        for step in 0..260 {
            let id = (rand(&mut x) % 90) as i64;
            let key = Value::Int(id);
            let what = rand(&mut x) % 100;
            let when = format!("seed {seed}, step {step}, {what}");
            match what {
                // a new row, or another in its place
                0..=39 => {
                    let v = (rand(&mut x) % 8 != 0).then(|| vector(&mut x));
                    let body = format!("列 {step} {}", "長 ".repeat((rand(&mut x) % 400) as usize));
                    db.sql("INSERT OR REPLACE INTO t VALUES ($1, $2, $3, $4)", &[key, Value::Text(body.clone()), Value::Int(step), v.clone().map_or(Value::Null, Value::Vector)]).unwrap();
                    model.insert(id, (body, v));
                }
                // the text alone, the vector alone, neither
                40..=49 => {
                    db.sql("UPDATE t SET body = $2 WHERE id = $1", &[key, Value::Text(format!("列 {when}"))]).unwrap();
                    if let Some(r) = model.get_mut(&id) {
                        r.0 = format!("列 {when}");
                    }
                }
                50..=59 => {
                    // (now and then the vector it has, but for the sign of a zero)
                    let mut v = match model.get(&id).and_then(|r| r.1.clone()) {
                        Some(v) if what < 53 => v,
                        _ => vector(&mut x),
                    };
                    v[7] = if step % 2 == 0 { 0.0 } else { -0.0 };
                    db.sql("UPDATE t SET v = $2 WHERE id = $1", &[key, Value::Vector(v.clone())]).unwrap();
                    if let Some(r) = model.get_mut(&id) {
                        r.1 = Some(v);
                    }
                }
                60..=64 => {
                    db.sql("UPDATE t SET n = n + 1 WHERE id < $1", &[key]).unwrap();
                }
                // another key for the row, with its vector
                65..=69 => {
                    let to = 1000 + step;
                    db.sql("UPDATE t SET id = $2 WHERE id = $1", &[key, Value::Int(to)]).unwrap();
                    if let Some(r) = model.remove(&id) {
                        model.insert(to, r);
                    }
                }
                70..=79 => {
                    db.sql("DELETE FROM t WHERE id = $1 OR id > $2", &[key, Value::Int(1000 + step - 60)]).unwrap();
                    model.retain(|k, _| *k != id && *k <= 1000 + step - 60);
                }
                // a transaction that takes it all back
                80..=83 => {
                    let s = Session::new(false);
                    db.sql_in(&s, "BEGIN", &[]).unwrap();
                    db.sql_in(&s, "DELETE FROM t WHERE id < 50", &[]).unwrap();
                    db.sql_in(&s, "UPDATE t SET v = $1", &[Value::Vector(vector(&mut x))]).unwrap();
                    db.sql_in(&s, "ROLLBACK", &[]).unwrap();
                }
                84..=88 => db.checkpoint().unwrap(),
                89..=90 => {
                    db.vacuum().unwrap();
                    the_same(&db, &model, &mut x, &format!("{when}, after VACUUM"));
                }
                91..=93 => {
                    drop(db);
                    db = Database::open_with("v", options(&io, budget)).unwrap();
                    the_same(&db, &model, &mut x, &format!("{when}, opened again"));
                }
                // what a process leaves that is killed here: the rest is replayed
                94..=96 => {
                    let image = io.image();
                    drop(db);
                    io = Arc::new(SimIo::from_image(image));
                    db = Database::open_with("v", options(&io, budget)).unwrap();
                    the_same(&db, &model, &mut x, &format!("{when}, replayed"));
                }
                // an index that is built from the rows there are
                _ => {
                    db.sql("DROP RETRIEVAL INDEX t_v; CREATE RETRIEVAL INDEX t_v ON t (body) VECTOR v; DROP RETRIEVAL INDEX t_x; CREATE RETRIEVAL INDEX t_x ON t (body) CHUNK 60 OVERLAP 8", &[]).unwrap();
                    the_same(&db, &model, &mut x, &format!("{when}, another index"));
                }
            }
            if step % 20 == 19 {
                the_same(&db, &model, &mut x, &when);
            }
        }
    }
}

#[test]
fn a_vector_lies_once_in_the_file() {
    let io = Arc::new(SimIo::new());
    let db = Database::create_with("v", schema(), options(&io, None)).unwrap();
    db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT NOT NULL, v VECTOR(2000))", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX t_v ON t (body) VECTOR v", &[]).unwrap();
    for i in 0..400i64 {
        let v: Vec<f32> = (0..2000).map(|j| ((i * 7919 + j * 104729) % 1000) as f32).collect();
        db.sql("INSERT INTO t VALUES ($1, $2, $3)", &[Value::Int(i), Value::Text(format!("短文 {i}")), Value::Vector(v)]).unwrap();
    }
    db.vacuum().unwrap();
    // 400 vectors of 8,000 bytes: 3.2 MB once as they are, 0.8 MB each time as bytes
    let size = io.image().len();
    assert!(size < 5_400_000, "{size} bytes for 3.2 MB of vectors\n{}", db.storage_report());
    db.check().unwrap();
}

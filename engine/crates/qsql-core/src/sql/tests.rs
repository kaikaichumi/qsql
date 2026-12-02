use std::sync::Arc;

use super::*;
use crate::store::io::SimIo;
use crate::{AttrType, Database, Options, Schema, StatsScope};

fn schema() -> Schema {
    Schema { dim: 4, attrs: vec![("year".into(), AttrType::Int), ("source".into(), AttrType::Text)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn db() -> Database {
    let io: Arc<dyn crate::store::io::Io> = Arc::new(SimIo::new());
    Database::create_with("sim.qsql", schema(), Options { io: Some(io), ..Options::default() }).unwrap()
}

fn q(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.sql(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows
}

fn fails(db: &Database, sql: &str, what: &str) {
    match db.sql(sql, &[]) {
        Ok(r) => panic!("{sql}: expected an error with {what:?}, got {:?}", r.last().map(|r| &r.rows)),
        Err(e) => assert!(e.to_string().contains(what), "{sql}: {e}"),
    }
}

fn i(v: i64) -> Value {
    Value::Int(v)
}

fn f(v: f64) -> Value {
    Value::Float(v)
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

const N: Value = Value::Null;

fn v4(x: f32) -> Value {
    Value::Vector(vec![x, 1.0 - x, 0.1, 0.0])
}

#[test]
fn statements_round_trip_through_the_engine() {
    let db = db();
    let r = db
        .sql(
            "BEGIN;
             PUT DOCUMENT 'd1' VERSION 1 TENANT 't' ACL ('g1') ATTRS (year => 2020, source => 'a') CHUNKS ((0, '颱風假 停班停課', $1), (1, '第二段 ''引號''', [0.0, 0.0, 1.0, 0.0]));
             PUT DOCUMENT 'd2' VERSION 1 TENANT 't' ACL ('g2') ATTRS (year => 2024, source => 'b') CHUNKS ((0, '所得稅 申報', $2));
             SET MEMBERSHIP 'u' GROUPS ('g1');
             COMMIT;",
            &[v4(0.9), v4(0.1)],
        )
        .unwrap();
    assert_eq!(r.len(), 5);
    assert_eq!(r[4].columns, vec!["csn"]);

    let r = db.sql("SELECT rank, chunk_id, score, text FROM retrieve(mode => 'lexical', text => '颱風') FETCH FIRST 5 ROWS ONLY", &[]).unwrap();
    assert_eq!(r[0].rows.len(), 1);
    assert_eq!(r[0].rows[0][1], t("d1#1#0"));
    assert_eq!(r[0].rows[0][3], t("颱風假 停班停課"));
    assert_eq!(r[0].plan.as_ref().unwrap().method, "bm25");

    // the principal and the filter apply before the top k
    let r = db.sql("SELECT * FROM retrieve(mode => 'dense', vector => $1) AS PRINCIPAL 'u' FETCH FIRST 10 ROWS ONLY", &[v4(0.1)]).unwrap();
    assert_eq!(r[0].columns, vec!["chunk_id", "doc_id", "version", "score"]);
    assert!(r[0].rows.iter().all(|row| row[1] == t("d1")), "{:?}", r[0].rows);
    let r = db.sql("SELECT chunk_id FROM retrieve(mode => 'dense', vector => $1) WHERE year >= 2024 AND source IN ('a', 'b') LIMIT 10", &[v4(0.1)]).unwrap();
    assert_eq!(r[0].rows, vec![vec![t("d2#1#0")]]);
    let r = db.sql("SELECT chunk_id FROM retrieve(mode => 'dense', vector => [0.9, 0.1, 0.1, 0]) WHERE NOT (tenant = 't') OR year < 2021 FETCH FIRST 10 ROWS ONLY", &[]).unwrap();
    assert_eq!(r[0].rows.len(), 2);

    // hybrid with fusion arguments and approximate fetch
    let r = db.sql("SELECT chunk_id, details FROM retrieve(mode => 'hybrid', text => '申報', vector => $1, fusion => linear(0.8), window => 20) FETCH APPROX (0.9) FIRST 2 ROWS ONLY", &[v4(0.1)]).unwrap();
    assert_eq!(r[0].rows[0][0], t("d2#1#0"));
    assert!(matches!(&r[0].rows[0][1], Value::Json(j) if j["lexical_weight"] == 0.8));
    assert_eq!(r[0].plan.as_ref().unwrap().reason, "linear");

    let r = db.sql("EXPLAIN SELECT chunk_id FROM retrieve(mode => 'dense', vector => $1) FETCH FIRST 1 ROWS ONLY", &[v4(0.1)]).unwrap();
    assert_eq!(r[0].columns[0], "strategy");
    let r = db.sql("WHY NOT 'd1#1#1' SELECT chunk_id FROM retrieve(mode => 'lexical', text => '颱風') FETCH FIRST 1 ROWS ONLY", &[]).unwrap();
    assert_eq!(r[0].rows[0][0], t("ANALYZER"));
    let r = db.sql("SELECT status(); SELECT scan('base'); SELECT acl_pairs(); SELECT analyzers(); SELECT analyze('zh_tw', '停課'); SELECT chunk_text('d2#1#0'); SELECT fusion_profile(); SELECT check()", &[]).unwrap();
    assert_eq!(r[1].rows.len(), 3);
    assert_eq!(r[2].rows.len(), 2);
    assert_eq!(r[5].rows[0][0], t("所得稅 申報"));
    assert_eq!(r[6].rows[0][0], Value::Null);

    db.sql("BEGIN; DELETE DOCUMENT 'd1'; GRANT 'g9' ON DOCUMENT 'd2'; REVOKE 'g2' ON DOCUMENT 'd2'; COMMIT", &[]).unwrap();
    assert_eq!(q(&db, "SELECT acl_pairs()"), vec![vec![t("d2"), t("g9")]]);
    db.sql("SET FUSION PROFILE '{\"bias\": -0.4, \"slope\": -5, \"pivot\": 0.7}'", &[]).unwrap();
    assert!(db.fusion_profile().is_some());
    db.sql("SET FUSION PROFILE NONE; CHECKPOINT", &[]).unwrap();
    assert!(db.fusion_profile().is_none());
    // a document statement outside a transaction commits by itself
    db.sql("PUT DOCUMENT 'd3' VERSION 1 TENANT 't' ATTRS (year => -5, source => 'c') CHUNKS ((0, '獨立提交', $1))", &[v4(0.5)]).unwrap();
    assert!(!db.in_transaction());
    assert_eq!(q(&db, "SELECT doc_id, year FROM retrieve(mode => 'lexical', text => '獨立') LIMIT 3"), vec![vec![t("d3"), i(-5)]]);
}

#[test]
fn bad_shapes_are_errors_with_positions() {
    let db = db();
    for (sql, what) in [
        ("SELECT nope FROM retrieve()", "unknown column nope"),
        ("SELECT chunk_id FROM table1", "no such table: table1"),
        ("SELECT chunk_id FROM retrieve(mode => 'dense', vector => $1)", "parameter $1 is not bound"),
        ("SELECT chunk_id FROM retrieve(mode => 'dense', vector => [1, 2])", "dimensions"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'x') WHERE nope = 1", "unknown column nope"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'x') WHERE year = 'a'", "expected an integer"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'x') FETCH FIRST 3", "expected ROWS"),
        ("PUT DOCUMENT 'd' VERSION 1 TENANT 't'", "needs CHUNKS"),
        ("SELECT chunk_id FROM retrieve(mode => 'sideways')", "channel"),
        ("TRUNCATE x", "expected a statement"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'unterminated", "unterminated string"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'x', nope => 1)", "unknown retrieve argument"),
        ("SELECT 1 FROM retrieve(mode => 'lexical', text => 'x') WHERE text LIKE '%a%'", "cannot be applied before the top k"),
        ("SELECT count(*) FROM retrieve(mode => 'lexical', text => 'x')", "put it in a subquery"),
        ("SELECT 1 FETCH APPROX FIRST 3 ROWS ONLY", "need retrieve"),
        ("SELECT a FROM (SELECT 1 AS a)", "needs an alias"),
        ("SELECT 1 +", "expected an expression"),
        ("SELECT select FROM x", "reserved word"),
        ("CREATE TABLE t (a FANCY)", "unknown type"),
        ("CREATE TABLE t (a INTEGER REFERENCES u)", "not supported"),
        ("SELECT * FROM a RIGHT JOIN b ON 1 = 1", "not supported"),
    ] {
        fails(&db, sql, what);
    }
}

#[test]
fn tables_hold_typed_rows_under_constraints() {
    let db = db();
    q(&db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER, score REAL DEFAULT 1.5, email TEXT UNIQUE)");
    assert_eq!(q(&db, "INSERT INTO users (name, age, email) VALUES ('amy', 30, 'a@x'), ('bob', 25, 'b@x') RETURNING id, name"), vec![vec![i(1), t("amy")], vec![i(2), t("bob")]]);
    assert_eq!(q(&db, "INSERT INTO users VALUES (10, 'cat', NULL, 2, NULL)"), vec![vec![i(1)]]);
    assert_eq!(q(&db, "INSERT INTO users (name) VALUES ('dan') RETURNING id"), vec![vec![i(11)]]);
    assert_eq!(
        q(&db, "SELECT * FROM users ORDER BY id"),
        vec![vec![i(1), t("amy"), i(30), f(1.5), t("a@x")], vec![i(2), t("bob"), i(25), f(1.5), t("b@x")], vec![i(10), t("cat"), N, f(2.0), N], vec![i(11), t("dan"), N, f(1.5), N]]
    );
    fails(&db, "INSERT INTO users (id, name) VALUES (1, 'x')", "primary key already exists");
    fails(&db, "INSERT INTO users (name, email) VALUES ('e', 'a@x')", "unique index users_email_key");
    fails(&db, "INSERT INTO users (age) VALUES (3)", "users.name must not be NULL");
    fails(&db, "INSERT INTO users (name, age) VALUES ('z', 'old')", "a TEXT value for a INTEGER column");
    fails(&db, "INSERT INTO users (name, age) VALUES ('z', 1.5)", "a REAL value for a INTEGER column");
    fails(&db, "INSERT INTO users (name) VALUES ('a', 'b')", "2 value(s) for 1 column(s)");
    assert_eq!(q(&db, "SELECT count(*) FROM users"), vec![vec![i(4)]]);

    assert_eq!(q(&db, "UPDATE users SET age = age + 1 WHERE age IS NOT NULL RETURNING id, age"), vec![vec![i(1), i(31)], vec![i(2), i(26)]]);
    // every row moves onto its neighbour's old key: checked at the end of the statement
    assert_eq!(q(&db, "UPDATE users SET id = id + 1"), vec![vec![i(4)]]);
    assert_eq!(q(&db, "SELECT id FROM users ORDER BY id"), vec![vec![i(2)], vec![i(3)], vec![i(11)], vec![i(12)]]);
    fails(&db, "UPDATE users SET email = 'b@x' WHERE name = 'amy'", "unique index users_email_key");
    assert_eq!(q(&db, "SELECT email FROM users WHERE name = 'amy'"), vec![vec![t("a@x")]]);
    assert_eq!(q(&db, "DELETE FROM users WHERE name LIKE 'c%' RETURNING name"), vec![vec![t("cat")]]);

    q(&db, "INSERT INTO users (id, name, age) VALUES (2, 'amy2', 1) ON CONFLICT (id) DO UPDATE SET name = excluded.name, age = users.age + excluded.age");
    assert_eq!(q(&db, "SELECT name, age, email FROM users WHERE id = 2"), vec![vec![t("amy2"), i(32), t("a@x")]]);
    assert_eq!(q(&db, "INSERT OR IGNORE INTO users (id, name) VALUES (2, 'zzz')"), vec![vec![i(0)]]);
    assert_eq!(q(&db, "INSERT INTO users (id, name) VALUES (2, 'zzz') ON CONFLICT DO NOTHING"), vec![vec![i(0)]]);
    // replacing takes out the row with the key and the row with the same unique value
    q(&db, "INSERT OR REPLACE INTO users (id, name, email) VALUES (2, 'new', 'b@x')");
    assert_eq!(q(&db, "SELECT id, name, email FROM users ORDER BY id"), vec![vec![i(2), t("new"), t("b@x")], vec![i(12), t("dan"), N]]);

    // a table without a primary key numbers its rows
    q(&db, "CREATE TABLE log (msg TEXT)");
    q(&db, "INSERT INTO log VALUES ('a'), ('b'), ('c')");
    assert_eq!(q(&db, "SELECT rowid, msg FROM log ORDER BY rowid"), vec![vec![i(1), t("a")], vec![i(2), t("b")], vec![i(3), t("c")]]);
    q(&db, "DELETE FROM log WHERE rowid = 2; UPDATE log SET msg = msg || '!' WHERE rowid = 3");
    assert_eq!(q(&db, "SELECT * FROM log"), vec![vec![t("a")], vec![t("c!")]]);
    assert_eq!(q(&db, "INSERT INTO log DEFAULT VALUES RETURNING rowid, msg"), vec![vec![i(4), N]]);

    // a column added later reads as its default in the rows written before
    q(&db, "ALTER TABLE users ADD COLUMN note TEXT DEFAULT 'n/a'");
    q(&db, "INSERT INTO users (name, note) VALUES ('eve', 'hi')");
    assert_eq!(q(&db, "SELECT name, note FROM users ORDER BY id"), vec![vec![t("new"), t("n/a")], vec![t("dan"), t("n/a")], vec![t("eve"), t("hi")]]);
    fails(&db, "ALTER TABLE users ADD COLUMN must INTEGER NOT NULL", "needs a DEFAULT");

    // a composite key, other types
    q(&db, "CREATE TABLE kv (k1 TEXT, k2 INTEGER, v JSON, ok BOOLEAN, raw BLOB, emb VECTOR(2), PRIMARY KEY (k1, k2))");
    db.sql("INSERT INTO kv VALUES ('a', 1, '{\"x\": [1, 2]}', TRUE, $1, [1, 0]), ('a', 2, '3', FALSE, NULL, $2), ('b', 1, NULL, NULL, NULL, NULL)", &[Value::Blob(vec![0, 255]), Value::Vector(vec![0.0, 2.0])]).unwrap();
    assert_eq!(q(&db, "SELECT json_extract(v, '$.x[1]'), ok, raw, vector_distance(emb, [0, 0]) FROM kv WHERE k1 = 'a' AND k2 = 1"), vec![vec![i(2), Value::Bool(true), Value::Blob(vec![0, 255]), f(1.0)]]);
    assert_eq!(q(&db, "SELECT k2 FROM kv WHERE k1 = 'a' AND k2 > 1"), vec![vec![i(2)]]);
    assert_eq!(q(&db, "SELECT k1, k2 FROM kv WHERE ok IS NULL"), vec![vec![t("b"), i(1)]]);
    fails(&db, "INSERT INTO kv VALUES ('a', 1, NULL, NULL, NULL, NULL)", "primary key already exists");
    fails(&db, "INSERT INTO kv VALUES ('c', 1, 'not json', NULL, NULL, NULL)", "not JSON");
    fails(&db, "INSERT INTO kv VALUES ('c', 1, NULL, NULL, NULL, [1, 2, 3])", "3 dimensions for VECTOR(2)");
    fails(&db, "CREATE TABLE bad (v JSON PRIMARY KEY)", "cannot be part of the primary key");
    // ON CONFLICT names one constraint; a conflict on another one is still an error (as in
    // SQLite and PostgreSQL)
    q(&db, "CREATE TABLE c (id INTEGER PRIMARY KEY, a INTEGER, u INTEGER UNIQUE); INSERT INTO c VALUES (1, 10, 100), (2, 20, 200)");
    q(&db, "INSERT INTO c VALUES (1, 11, 200) ON CONFLICT (id) DO UPDATE SET a = excluded.a");
    fails(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT (id) DO UPDATE SET a = excluded.a", "unique index c_u_key");
    q(&db, "INSERT INTO c VALUES (3, 12, 200) ON CONFLICT (u) DO UPDATE SET a = excluded.a");
    assert_eq!(q(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT DO NOTHING"), vec![vec![i(0)]]);
    fails(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT (id) DO NOTHING", "unique index c_u_key");
    fails(&db, "INSERT INTO c VALUES (1, 11, 300) ON CONFLICT (u) DO NOTHING", "primary key already exists");
    fails(&db, "INSERT INTO c VALUES (1, 1, 1) ON CONFLICT (a) DO NOTHING", "no primary key or unique index");
    assert_eq!(q(&db, "INSERT INTO c VALUES (1, 500, 100) ON CONFLICT (id) DO UPDATE SET a = c.a + excluded.a WHERE excluded.a > 1000"), vec![vec![i(0)]]);
    assert_eq!(q(&db, "SELECT * FROM c ORDER BY id"), vec![vec![i(1), i(11), i(100)], vec![i(2), i(12), i(200)]]);
    q(&db, "DROP TABLE c");
    let r = q(&db, "SELECT tables()");
    assert_eq!(r.iter().map(|row| (row[0].clone(), row[1].clone())).collect::<Vec<_>>(), vec![(t("kv"), i(3)), (t("log"), i(3)), (t("users"), i(3))]);
    q(&db, "DROP TABLE log; DROP TABLE IF EXISTS log; CREATE TABLE IF NOT EXISTS kv (x INTEGER)");
    fails(&db, "DROP TABLE log", "no such table");
}

#[test]
fn a_transaction_sees_its_own_changes_and_nobody_else_does() {
    let db = db();
    q(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')");
    q(&db, "BEGIN; INSERT INTO t VALUES (2, 'b'); UPDATE t SET v = 'A' WHERE id = 1");
    let all = "SELECT id, v FROM t ORDER BY id";
    assert_eq!(q(&db, all), vec![vec![i(1), t("A")], vec![i(2), t("b")]]);
    assert_eq!(db.sql_committed(all, &[]).unwrap()[0].rows, vec![vec![i(1), t("a")]]);
    assert!(db.sql_committed("INSERT INTO t VALUES (9, 'x')", &[]).is_err());
    // a statement that fails changes nothing, and the transaction goes on
    fails(&db, "INSERT INTO t VALUES (3, 'c'), (2, 'dup')", "primary key already exists");
    fails(&db, "UPDATE t SET id = 2", "primary key already exists");
    assert_eq!(q(&db, all), vec![vec![i(1), t("A")], vec![i(2), t("b")]]);
    q(&db, "DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (1, 'again')");
    assert_eq!(q(&db, "SELECT v FROM t WHERE id = 1"), vec![vec![t("again")]]);
    q(&db, "ROLLBACK");
    assert_eq!(q(&db, all), vec![vec![i(1), t("a")]]);

    // schema changes are transactional too
    q(&db, "BEGIN; CREATE TABLE u (x INTEGER); INSERT INTO u VALUES (5); CREATE INDEX u_x ON u (x)");
    assert_eq!(q(&db, "SELECT x FROM u WHERE x = 5"), vec![vec![i(5)]]);
    assert!(db.sql_committed("SELECT x FROM u", &[]).unwrap_err().to_string().contains("no such table"));
    q(&db, "COMMIT");
    assert_eq!(db.sql_committed("SELECT x FROM u WHERE x = 5", &[]).unwrap()[0].rows, vec![vec![i(5)]]);
    q(&db, "BEGIN; DROP TABLE u");
    fails(&db, "SELECT x FROM u", "no such table");
    q(&db, "ROLLBACK");
    assert_eq!(q(&db, "SELECT x FROM u"), vec![vec![i(5)]]);
    // tables and documents commit together
    db.sql("BEGIN; INSERT INTO t VALUES (7, 'doc'); PUT DOCUMENT 'd7' VERSION 1 TENANT 't' ATTRS (year => 1, source => 's') CHUNKS ((0, '一起提交', $1)); COMMIT", &[v4(0.3)]).unwrap();
    assert_eq!(q(&db, "SELECT t.v FROM retrieve(mode => 'lexical', text => '提交') r JOIN t ON t.v = 'doc' AND r.doc_id = 'd' || CAST(t.id AS TEXT) LIMIT 1"), vec![vec![t("doc")]]);
}

fn staff(db: &Database) {
    q(db, "CREATE TABLE dept (id INTEGER PRIMARY KEY, name TEXT); CREATE TABLE emp (id INTEGER PRIMARY KEY, name TEXT, dept INTEGER, salary REAL, boss INTEGER)");
    q(db, "INSERT INTO dept VALUES (1, 'eng'), (2, 'ops'), (3, 'empty')");
    q(db, "INSERT INTO emp VALUES (1, 'ann', 1, 100, NULL), (2, 'bo', 1, 80, 1), (3, 'cy', 2, 60, 1), (4, 'di', 2, 70, 3), (5, 'ed', NULL, 50, NULL)");
}

#[test]
fn queries_join_group_order_and_nest() {
    let db = db();
    staff(&db);
    let names = |sql: &str| -> Vec<String> {
        q(&db, sql)
            .into_iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Text(s) => s.clone(),
                        Value::Null => "-".into(),
                        Value::Int(n) => n.to_string(),
                        Value::Float(x) => format!("{x}"),
                        Value::Bool(b) => b.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    };
    assert_eq!(names("SELECT e.name, d.name FROM emp e JOIN dept d ON d.id = e.dept ORDER BY e.id"), ["ann eng", "bo eng", "cy ops", "di ops"]);
    assert_eq!(names("SELECT e.name, d.name FROM emp e LEFT JOIN dept d ON d.id = e.dept ORDER BY e.id"), ["ann eng", "bo eng", "cy ops", "di ops", "ed -"]);
    assert_eq!(names("SELECT e.name, d.name FROM emp e, dept d WHERE d.id = e.dept AND d.name = 'ops' ORDER BY e.id"), ["cy ops", "di ops"]);
    assert_eq!(names("SELECT d.name, count(e.id), sum(e.salary) FROM dept d LEFT JOIN emp e ON e.dept = d.id GROUP BY d.name ORDER BY d.name"), ["empty 0 -", "eng 2 180", "ops 2 130"]);
    assert_eq!(names("SELECT d.name, e.name FROM dept d LEFT JOIN emp e ON e.dept = d.id AND e.salary > 75 ORDER BY d.id, e.id"), ["eng ann", "eng bo", "ops -", "empty -"]);
    assert_eq!(names("SELECT dept, avg(salary) AS a FROM emp GROUP BY dept HAVING count(*) > 1 ORDER BY a DESC"), ["1 90", "2 65"]);
    assert_eq!(names("SELECT name FROM emp WHERE salary > (SELECT avg(salary) FROM emp) ORDER BY name"), ["ann", "bo"]);
    assert_eq!(names("SELECT name FROM emp WHERE dept IN (SELECT id FROM dept WHERE name = 'ops') ORDER BY 1"), ["cy", "di"]);
    assert_eq!(names("SELECT name FROM emp e WHERE EXISTS (SELECT 1 FROM emp s WHERE s.boss = e.id) ORDER BY name"), ["ann", "cy"]);
    assert_eq!(names("SELECT name FROM emp e WHERE NOT EXISTS (SELECT 1 FROM emp s WHERE s.boss = e.id) ORDER BY name"), ["bo", "di", "ed"]);
    assert_eq!(names("SELECT name, (SELECT count(*) FROM emp s WHERE s.boss = e.id) FROM emp e ORDER BY id"), ["ann 2", "bo 0", "cy 1", "di 0", "ed 0"]);
    assert_eq!(names("SELECT e.name, b.name FROM emp e JOIN emp b ON b.id = e.boss ORDER BY e.id"), ["bo ann", "cy ann", "di cy"]);
    assert_eq!(names("SELECT name FROM emp WHERE dept NOT IN (1) ORDER BY id"), ["cy", "di"]);
    assert_eq!(names("SELECT name FROM emp WHERE dept NOT IN (SELECT dept FROM emp WHERE id = 5) ORDER BY id"), Vec::<String>::new());
    assert_eq!(names("SELECT DISTINCT dept FROM emp ORDER BY dept"), ["-", "1", "2"]);
    assert_eq!(names("SELECT name FROM emp ORDER BY salary DESC LIMIT 2 OFFSET 1"), ["bo", "di"]);
    assert_eq!(names("SELECT name FROM emp ORDER BY salary DESC OFFSET 3 ROWS FETCH FIRST 5 ROWS ONLY"), ["cy", "ed"]);
    assert_eq!(names("SELECT name FROM emp ORDER BY dept NULLS LAST, name DESC"), ["bo", "ann", "di", "cy", "ed"]);
    assert_eq!(names("SELECT name FROM emp ORDER BY dept DESC, salary"), ["cy", "di", "bo", "ann", "ed"]);
    assert_eq!(names("WITH rich AS (SELECT * FROM emp WHERE salary >= 70) SELECT count(*) FROM rich"), ["3"]);
    assert_eq!(names("WITH rich AS (SELECT * FROM emp WHERE salary >= 70) SELECT a.name, b.name FROM rich a JOIN rich b ON b.id = a.boss"), ["bo ann"]);
    assert_eq!(names("SELECT name FROM dept UNION SELECT name FROM emp ORDER BY name LIMIT 3"), ["ann", "bo", "cy"]);
    assert_eq!(names("SELECT count(*) FROM (SELECT dept FROM emp UNION ALL SELECT id FROM dept) x"), ["8"]);
    assert_eq!(names("SELECT id FROM dept EXCEPT SELECT dept FROM emp ORDER BY 1"), ["3"]);
    assert_eq!(names("SELECT id FROM dept INTERSECT SELECT dept FROM emp ORDER BY 1"), ["1", "2"]);
    assert_eq!(names("SELECT upper(name) || '!', CASE WHEN salary >= 80 THEN 'hi' ELSE 'lo' END, length(name) FROM emp WHERE name LIKE '%n%' ORDER BY id"), ["ANN! hi 3"]);
    assert_eq!(names("SELECT x.d, x.n FROM (SELECT dept AS d, count(*) AS n FROM emp WHERE dept IS NOT NULL GROUP BY dept) AS x WHERE x.n = 2 ORDER BY x.d"), ["1 2", "2 2"]);
    assert_eq!(names("SELECT 1 + 2 * 3, 7 / 2, 7.0 / 2, 'a' || 'b', CAST('12' AS INTEGER) + 1, NULL IS NULL, 2 BETWEEN 1 AND 3, -(2 - 5), 7 % 4"), ["7 3 3.5 ab 13 true true 3 3"]);
    assert_eq!(names("SELECT salary >= 70 AS rich, count(*) FROM emp GROUP BY rich ORDER BY 1"), ["false 2", "true 3"]);
    assert_eq!(names("SELECT dept, count(*) FROM emp GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 2"), ["1 2", "2 2"]);
    assert_eq!(names("SELECT count(*), sum(salary), max(name) FROM emp WHERE id > 100"), ["0 - -"]);
    assert_eq!(names("SELECT group_concat(name, '+'), count(DISTINCT dept), min(salary), max(salary) FROM emp WHERE dept = 1"), ["ann+bo 1 80 100"]);
    assert_eq!(names("SELECT count(DISTINCT dept), count(dept), count(*) FROM emp"), ["2 4 5"]);
    assert_eq!(names("VALUES (1, 'a'), (2, 'b') ORDER BY 1 DESC"), ["2 b", "1 a"]);
    assert_eq!(names("SELECT name FROM emp WHERE id IN (1, 3, 99) OR (dept = 2 AND NOT salary < 65) ORDER BY id"), ["ann", "cy", "di"]);
    assert_eq!(names("SELECT coalesce(boss, 0), nullif(dept, 1), typeof(salary), round(salary / 3, 1) FROM emp WHERE id = 2"), ["1 - real 26.7"]);
    assert_eq!(names("SELECT e.name FROM emp e WHERE e.salary = (SELECT max(s.salary) FROM emp s WHERE s.dept = e.dept) ORDER BY 1"), ["ann", "di"]);
    assert_eq!(names("SELECT d.name FROM dept d WHERE (SELECT count(*) FROM emp e WHERE e.dept = d.id) = 0"), ["empty"]);
    // a subquery that reaches its table through a key whose bound comes from the outer row
    assert_eq!(names("SELECT name, (SELECT count(*) FROM emp q WHERE q.id < e.id) FROM emp e ORDER BY id"), ["ann 0", "bo 1", "cy 2", "di 3", "ed 4"]);
    assert_eq!(names("SELECT name FROM emp e WHERE (SELECT max(q.id) FROM emp q WHERE q.id = e.boss) >= 3"), ["di"]);
    assert_eq!(names("SELECT d.name, (SELECT group_concat(e.name) FROM emp e WHERE e.id BETWEEN d.id AND d.id + 1) FROM dept d ORDER BY d.id"), ["eng ann,bo", "ops bo,cy", "empty cy,di"]);
    let r = db.sql("SELECT name FROM emp WHERE salary > $1 AND name != $2 ORDER BY 1", &[Value::Float(65.0), t("ann")]).unwrap();
    assert_eq!(r[0].rows, vec![vec![t("bo")], vec![t("di")]]);
    assert_eq!(db.sql("SELECT e.name AS who, salary * 2 FROM emp e LIMIT 0", &[]).unwrap()[0].columns, vec!["who", "salary * 2"]);

    fails(&db, "SELECT nope FROM emp", "unknown column nope");
    fails(&db, "SELECT name FROM emp e JOIN dept d ON d.id = e.dept", "column name is ambiguous");
    fails(&db, "SELECT name FROM emp WHERE name = 1", "cannot compare TEXT with INTEGER");
    fails(&db, "SELECT name FROM emp WHERE count(*) > 1", "is an aggregate and cannot be used here");
    fails(&db, "SELECT name, count(*) FROM emp GROUP BY dept", "must appear in GROUP BY");
    fails(&db, "SELECT sum(count(*)) FROM emp", "cannot be nested");
    fails(&db, "SELECT 1 / (id - 1) FROM emp", "division by zero");
    fails(&db, "SELECT (SELECT id FROM emp)", "returned 5 rows");
    fails(&db, "SELECT name FROM emp WHERE salary", "a condition must be BOOLEAN");
    fails(&db, "SELECT 9223372036854775807 + 1", "integer overflow");
    fails(&db, "SELECT id FROM emp UNION SELECT id, name FROM emp", "1 and 2 columns");
    fails(&db, "SELECT * FROM emp e JOIN emp e ON 1 = 1", "appears twice in FROM");
    fails(&db, "INSERT INTO emp (nope) VALUES (1)", "no such column nope");
    fails(&db, "UPDATE emp SET name = 'x', name = 'y'", "set twice");
}

#[test]
fn indexes_change_the_path_not_the_answer() {
    let db = db();
    q(&db, "CREATE TABLE items (id INTEGER PRIMARY KEY, cat TEXT, price INTEGER, sku TEXT)");
    let values: Vec<String> = (0..200).map(|n| format!("({n}, 'c{}', {}, 's{n}')", n % 10, n * 7 % 100)).collect();
    q(&db, &format!("INSERT INTO items VALUES {}", values.join(", ")));
    q(&db, "CREATE TABLE cats (name TEXT PRIMARY KEY, label TEXT); INSERT INTO cats VALUES ('c3', 'three'), ('c4', 'four'), ('zz', 'last')");
    let probes = [
        "SELECT id FROM items WHERE cat = 'c3' ORDER BY id",
        "SELECT id FROM items WHERE cat = 'c3' AND price >= 50 ORDER BY id",
        "SELECT id FROM items WHERE cat = 'c3' AND price BETWEEN 20 AND 60 ORDER BY id",
        "SELECT id FROM items WHERE cat IN ('c1', 'c9', 'nope') AND price < 30 ORDER BY id",
        "SELECT id FROM items WHERE sku = 's77'",
        "SELECT id FROM items WHERE id > 190 AND id <= 195 ORDER BY id",
        "SELECT id FROM items WHERE id IN (5, 3, 500) ORDER BY id",
        "SELECT id FROM items WHERE cat > 'c8' ORDER BY id",
        "SELECT id FROM items WHERE price = 7.0 ORDER BY id",
        "SELECT id FROM items WHERE price = 7.5 ORDER BY id",
        "SELECT c.label, count(*), min(i.price) FROM cats c JOIN items i ON i.cat = c.name GROUP BY c.label ORDER BY 1",
        "SELECT c.name, count(i.id) FROM cats c LEFT JOIN items i ON i.cat = c.name AND i.price > 90 GROUP BY c.name ORDER BY 1",
        "SELECT count(*) FROM items a JOIN items b ON b.cat = a.cat AND b.price = a.price WHERE a.id < 20",
    ];
    let before: Vec<_> = probes.iter().map(|p| q(&db, p)).collect();
    assert_eq!(before[0].len(), 20);
    assert_eq!(before[4], vec![vec![i(77)]]);
    assert_eq!(before[9], Vec::<Vec<Value>>::new());
    q(&db, "CREATE INDEX items_cat ON items (cat, price); CREATE UNIQUE INDEX items_sku ON items (sku); CREATE INDEX IF NOT EXISTS items_cat ON items (cat)");
    for (p, expect) in probes.iter().zip(&before) {
        assert_eq!(&q(&db, p), expect, "{p}");
    }
    let steps = |sql: &str| -> String { q(&db, &format!("EXPLAIN {sql}")).into_iter().map(|r| format!("{:?}", r[0])).collect::<Vec<_>>().join("\n") };
    assert!(steps(probes[0]).contains("index items_cat (1 equal column(s))"), "{}", steps(probes[0]));
    assert!(steps(probes[1]).contains("index items_cat (1 equal column(s) and a range)"), "{}", steps(probes[1]));
    assert!(steps(probes[3]).contains("index items_cat (0 equal column(s) and a list)"), "{}", steps(probes[3]));
    assert!(steps(probes[4]).contains("index items_sku"), "{}", steps(probes[4]));
    assert!(steps(probes[5]).contains("primary key (0 equal column(s) and a range)"), "{}", steps(probes[5]));
    assert!(steps(probes[10]).contains("i: join by index items_cat"), "{}", steps(probes[10]));
    assert!(steps("SELECT id FROM items WHERE price = 7").contains("full scan"));

    fails(&db, "INSERT INTO items VALUES (900, 'c1', 1, 's5')", "unique index items_sku");
    fails(&db, "CREATE UNIQUE INDEX bad ON items (cat)", "two rows have the same values");
    fails(&db, "CREATE INDEX items_sku ON items (cat)", "already exists");
    q(&db, "UPDATE items SET cat = 'zz' WHERE id = 3; DELETE FROM items WHERE id = 13");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(3)]]);
    assert_eq!(q(&db, probes[0]).len(), 18);
    // inside a transaction the index shows the transaction's rows
    q(&db, "BEGIN; INSERT INTO items VALUES (901, 'zz', 5, 's901'); DELETE FROM items WHERE id = 3");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(901)]]);
    assert_eq!(q(&db, "SELECT id FROM items WHERE sku = 's901'"), vec![vec![i(901)]]);
    fails(&db, "INSERT INTO items VALUES (902, 'zz', 5, 's901')", "unique index items_sku");
    q(&db, "ROLLBACK");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(3)]]);
    q(&db, "CHECKPOINT");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(3)]]);
    assert_eq!(q(&db, probes[0]).len(), 18);
    q(&db, "DROP INDEX items_cat; DROP INDEX IF EXISTS items_cat");
    assert_eq!(q(&db, probes[0]).len(), 18);
    assert!(steps(probes[0]).contains("full scan"));
}

#[test]
fn a_retrieval_joins_tables_before_its_top_k() {
    let db = db();
    q(&db, "CREATE TABLE meta (doc TEXT PRIMARY KEY, cat TEXT, owner INTEGER)");
    q(&db, "BEGIN");
    for n in 0..40 {
        // vectors along a line: the query at 0 is nearest to the lowest numbers
        let x = n as f32 / 40.0;
        db.sql(
            &format!("PUT DOCUMENT 'd{n:02}' VERSION 1 TENANT 't' ATTRS (year => {}, source => 's') CHUNKS ((0, '颱風 文件 {n}', $1), (1, '颱風 第二段 {n}', $2))", 2000 + n),
            &[Value::Vector(vec![x, 0.0, 0.0, 1.0]), Value::Vector(vec![x + 0.001, 0.0, 0.0, 1.0])],
        )
        .unwrap();
        // every fourth document is in category x; d39 has no row at all
        if n != 39 {
            q(&db, &format!("INSERT INTO meta VALUES ('d{n:02}', '{}', {})", if n % 4 == 3 { "x" } else { "y" }, n % 2));
        }
    }
    q(&db, "COMMIT");
    let query = [Value::Vector(vec![0.0, 0.0, 0.0, 1.0])];
    let run = |sql: &str| db.sql(sql, &query).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();

    // the nearest chunks of category x, although 3 of every 4 nearer documents are not in it
    let r = run("SELECT r.rank, r.doc_id, m.cat FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' FETCH FIRST 4 ROWS ONLY");
    assert_eq!(r.rows, vec![vec![i(1), t("d03"), t("x")], vec![i(2), t("d03"), t("x")], vec![i(3), t("d07"), t("x")], vec![i(4), t("d07"), t("x")]]);
    assert_eq!(r.eligible, Some(18), "9 documents of category x have a row, two chunks each");
    // the same through IN (subquery), combined with an attribute condition and a second table condition
    let r = run("SELECT doc_id, ordinal FROM retrieve(mode => 'dense', vector => $1) WHERE doc_id IN (SELECT doc FROM meta WHERE cat = 'x' AND owner = 1) AND year >= 2010 LIMIT 3");
    assert_eq!(r.rows, vec![vec![t("d11"), i(0)], vec![t("d11"), i(1)], vec![t("d15"), i(0)]]);
    assert_eq!(r.eligible, Some(14));
    let r = run("SELECT r.doc_id FROM retrieve(mode => 'hybrid', text => '颱風', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.owner = 0 AND r.year BETWEEN 2020 AND 2029 AND r.doc_id IN ('d20', 'd22', 'd23') LIMIT 10");
    assert_eq!(r.rows.len(), 4, "{:?}", r.rows);
    assert_eq!(r.eligible, Some(4));
    // a LEFT JOIN decorates the k results and never removes one
    let r = run("SELECT r.doc_id, m.cat FROM retrieve(mode => 'dense', vector => [1, 0, 0, 1]) r LEFT JOIN meta m ON m.doc = r.doc_id FETCH FIRST 3 ROWS ONLY");
    assert_eq!(r.rows, vec![vec![t("d39"), N], vec![t("d39"), N], vec![t("d38"), t("y")]]);
    assert_eq!(r.eligible, Some(80));
    // conditions on the ranking cut the ranked list
    let r = run("SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r WHERE r.rank <= 1 LIMIT 5");
    assert_eq!(r.rows, vec![vec![t("d00")]]);
    // ordering and stored columns of the k results
    let r = run("SELECT r.doc_id, r.year, r.tenant, r.text FROM retrieve(mode => 'dense', vector => $1) r ORDER BY r.year DESC, r.ordinal DESC LIMIT 4");
    assert_eq!(r.rows[0], vec![t("d01"), i(2001), t("t"), t("颱風 第二段 1")]);
    assert_eq!(r.rows[3][0], t("d00"));
    // filtering after the top k is something one asks for
    let r = run("SELECT count(*) FROM (SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r FETCH FIRST 8 ROWS ONLY) x JOIN meta m ON m.doc = x.doc_id WHERE m.cat = 'x'");
    assert_eq!(r.rows, vec![vec![i(2)]]);
    // a join on the chunk id
    q(&db, "CREATE TABLE picks (chunk TEXT, note TEXT); INSERT INTO picks VALUES ('d30#1#1', 'a'), ('d02#1#0', 'b'), ('gone#1#0', 'c')");
    let r = run("SELECT r.chunk_id, p.note FROM retrieve(mode => 'dense', vector => $1) r JOIN picks p ON p.chunk = r.chunk_id LIMIT 5");
    assert_eq!(r.rows, vec![vec![t("d02#1#0"), t("b")], vec![t("d30#1#1"), t("a")]]);
    assert_eq!(r.eligible, Some(2));

    let why = run("WHY NOT 'd00#1#0' SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert_eq!(why.rows[0][0], t("FILTER"));
    let why = run("WHY NOT 'd11#1#0' SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert_eq!(why.rows[0][0], t("CUTOFF"));
    let explain = run("EXPLAIN SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert!(format!("{:?}", explain.rows[0][4]).contains("the joined tables allow 9 document(s)"), "{:?}", explain.rows[0][4]);

    for (sql, what) in [
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r LEFT JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x'", "would filter after the top k"),
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.owner = r.year", "cannot be applied before the top k"),
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r WHERE r.version > 0", "cannot be applied before the top k"),
        ("SELECT 1 FROM meta m JOIN retrieve(mode => 'dense', vector => $1) r ON m.doc = r.doc_id", "must be the first item in FROM"),
        ("SELECT m.cat, count(*) FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id GROUP BY m.cat", "put it in a subquery"),
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r WHERE r.doc_id = 5", "doc_id and chunk_id are TEXT"),
    ] {
        let e = db.sql(sql, &query).unwrap_err().to_string();
        assert!(e.contains(what), "{sql}: {e}");
    }
}

#[test]
fn tables_survive_checkpoints_replay_and_a_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    let long: String = "長文".repeat(3000);
    {
        let db = Database::create(&path, schema()).unwrap();
        q(&db, "CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT, body TEXT, tag TEXT); CREATE INDEX notes_tag ON notes (tag)");
        q(&db, "BEGIN");
        for n in 0..3000 {
            db.sql("INSERT INTO notes VALUES ($1, $2, $3, $4)", &[i(n), t(&format!("title {n}")), if n % 100 == 0 { t(&long) } else { t("short") }, t(&format!("tag{}", n % 7))]).unwrap();
        }
        q(&db, "COMMIT");
        q(&db, "CREATE TABLE gone (x INTEGER); INSERT INTO gone VALUES (1)");
    } // closing checkpoints
    {
        let db = Database::open(&path).unwrap();
        assert_eq!(q(&db, "SELECT count(*), sum(length(body)) FROM notes"), vec![vec![i(3000), i(30 * 6000 + 2970 * 5)]]);
        assert_eq!(q(&db, "SELECT count(*) FROM notes WHERE tag = 'tag3'"), vec![vec![i(429)]]);
        assert_eq!(q(&db, "SELECT title, length(body) FROM notes WHERE id = 200"), vec![vec![t("title 200"), i(6000)]]);
        // changes that stay in the log: the process ends without a checkpoint
        q(&db, "UPDATE notes SET tag = 'moved', body = 'now short' WHERE id = 200; DELETE FROM notes WHERE id >= 2000; DROP TABLE gone; ALTER TABLE notes ADD COLUMN extra INTEGER DEFAULT 7");
        q(&db, "CREATE TABLE later (k TEXT PRIMARY KEY, v REAL); INSERT INTO later VALUES ('a', 1.5); CREATE UNIQUE INDEX later_v ON later (v)");
        // what a crash leaves is the file as it is now (a file that is open cannot be opened
        // a second time, so the copy stands for it)
        std::fs::copy(&path, dir.path().join("crashed.qsql")).unwrap();
    }
    let path = dir.path().join("crashed.qsql");
    for budget in [None, Some(64 << 20)] {
        let db = Database::open_with(&path, Options { memory_budget: budget, ..Options::default() }).unwrap();
        assert_eq!(q(&db, "SELECT count(*), sum(extra) FROM notes"), vec![vec![i(2000), i(14000)]], "budget {budget:?}");
        assert_eq!(q(&db, "SELECT id, body FROM notes WHERE tag = 'moved'"), vec![vec![i(200), t("now short")]]);
        assert_eq!(q(&db, "SELECT count(*) FROM notes WHERE tag = 'tag3'"), vec![vec![i(286)]]);
        assert_eq!(q(&db, "SELECT length(body) FROM notes WHERE id = 300"), vec![vec![i(6000)]]);
        assert_eq!(q(&db, "SELECT k FROM later WHERE v = 1.5"), vec![vec![t("a")]]);
        fails(&db, "INSERT INTO later VALUES ('b', 1.5)", "unique index later_v");
        fails(&db, "SELECT * FROM gone", "no such table");
        let names: Vec<Value> = q(&db, "SELECT tables()").into_iter().map(|r| r[0].clone()).collect();
        assert_eq!(names, vec![t("later"), t("notes")]);
        // replayed, then checkpointed on close: the second pass reads it from the pages
        drop(db);
    }
}

/// `?` for a parameter, as most drivers' users write it: the n-th of a text is its n-th value.
#[test]
fn question_marks_are_parameters_in_order() {
    let db = db();
    q(&db, "CREATE TABLE p (a INTEGER PRIMARY KEY, b TEXT)");
    db.sql("INSERT INTO p VALUES (?, ?), (?, ?)", &[i(1), t("x"), i(2), t("y")]).unwrap();
    assert_eq!(db.sql("SELECT b FROM p WHERE a = ? OR b = ? ORDER BY a", &[i(2), t("x")]).unwrap().pop().unwrap().rows, vec![vec![t("x")], vec![t("y")]]);
    // counted through the statements of one text
    db.sql("INSERT INTO p VALUES (?, ?); UPDATE p SET b = ? WHERE a = ?", &[i(3), t("z"), t("w"), i(1)]).unwrap();
    assert_eq!(q(&db, "SELECT b FROM p ORDER BY a"), vec![vec![t("w")], vec![t("y")], vec![t("z")]]);
    // one way or the other in a text
    for sql in ["SELECT ? + $1", "SELECT $1 + ?"] {
        assert!(db.sql(sql, &[i(1)]).unwrap_err().to_string().contains("not both"), "{sql}");
    }
    assert!(db.sql("SELECT ?, ?", &[i(1)]).unwrap_err().to_string().contains("parameter $2 is not bound"));
    // inside a string it is a character
    assert_eq!(db.sql("SELECT 'why?' || ?", &[t("!")]).unwrap().pop().unwrap().rows, vec![vec![t("why?!")]]);
}

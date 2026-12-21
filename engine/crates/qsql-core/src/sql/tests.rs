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
        ("SELECT nope FROM retrieve()", "no such column: nope"),
        ("SELECT chunk_id FROM table1", "no such table: table1"),
        ("SELECT chunk_id FROM retrieve(mode => 'dense', vector => $1)", "parameter $1 is not bound"),
        ("SELECT chunk_id FROM retrieve(mode => 'dense', vector => [1, 2])", "dimensions"),
        ("SELECT chunk_id FROM retrieve(mode => 'lexical', text => 'x') WHERE nope = 1", "no such column: nope"),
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
        ("SELECT 1 +", "expected an expression"),
        ("SELECT select FROM x", "reserved word"),
        ("CREATE TABLE t (a FANCY) STRICT", "unknown datatype for t.a"),
        ("CREATE TABLE t (a INTEGER REFERENCES)", "expected a name"),
        ("SELECT * FROM a RIGHT JOIN b ON 1 = 1", "no such table: a"),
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
    fails(&db, "INSERT INTO users (id, name) VALUES (1, 'x')", "UNIQUE constraint failed: users.id");
    fails(&db, "INSERT INTO users (name, email) VALUES ('e', 'a@x')", "UNIQUE constraint failed: users.email");
    fails(&db, "INSERT INTO users (age) VALUES (3)", "NOT NULL constraint failed: users.name");
    fails(&db, "INSERT INTO users (name, age) VALUES ('z', 'old')", "cannot store TEXT value in INTEGER column users.age");
    fails(&db, "INSERT INTO users (name, age) VALUES ('z', 1.5)", "cannot store REAL value in INTEGER column users.age");
    fails(&db, "INSERT INTO users (name) VALUES ('a', 'b')", "2 values for 1 columns");
    assert_eq!(q(&db, "SELECT count(*) FROM users"), vec![vec![i(4)]]);

    assert_eq!(q(&db, "UPDATE users SET age = age + 1 WHERE age IS NOT NULL RETURNING id, age"), vec![vec![i(1), i(31)], vec![i(2), i(26)]]);
    // every row moves onto its neighbour's old key: checked at the end of the statement
    assert_eq!(q(&db, "UPDATE users SET id = id + 1"), vec![vec![i(4)]]);
    assert_eq!(q(&db, "SELECT id FROM users ORDER BY id"), vec![vec![i(2)], vec![i(3)], vec![i(11)], vec![i(12)]]);
    fails(&db, "UPDATE users SET email = 'b@x' WHERE name = 'amy'", "UNIQUE constraint failed: users.email");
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
    fails(&db, "ALTER TABLE users ADD COLUMN must INTEGER NOT NULL", "Cannot add a NOT NULL column with default value NULL");

    // a composite key, other types
    q(&db, "CREATE TABLE kv (k1 TEXT, k2 INTEGER, v JSON, ok BOOLEAN, raw BLOB, emb VECTOR(2), PRIMARY KEY (k1, k2))");
    db.sql("INSERT INTO kv VALUES ('a', 1, '{\"x\": [1, 2]}', TRUE, $1, [1, 0]), ('a', 2, '3', FALSE, NULL, $2), ('b', 1, NULL, NULL, NULL, NULL)", &[Value::Blob(vec![0, 255]), Value::Vector(vec![0.0, 2.0])]).unwrap();
    assert_eq!(q(&db, "SELECT json_extract(v, '$.x[1]'), ok, raw, vector_distance(emb, [0, 0]) FROM kv WHERE k1 = 'a' AND k2 = 1"), vec![vec![i(2), Value::Bool(true), Value::Blob(vec![0, 255]), f(1.0)]]);
    assert_eq!(q(&db, "SELECT k2 FROM kv WHERE k1 = 'a' AND k2 > 1"), vec![vec![i(2)]]);
    assert_eq!(q(&db, "SELECT k1, k2 FROM kv WHERE ok IS NULL"), vec![vec![t("b"), i(1)]]);
    fails(&db, "INSERT INTO kv VALUES ('a', 1, NULL, NULL, NULL, NULL)", "UNIQUE constraint failed: kv.");
    fails(&db, "INSERT INTO kv VALUES ('c', 1, 'not json', NULL, NULL, NULL)", "not JSON");
    fails(&db, "INSERT INTO kv VALUES ('c', 1, NULL, NULL, NULL, [1, 2, 3])", "3 dimensions for VECTOR(2)");
    fails(&db, "CREATE TABLE bad (v JSON PRIMARY KEY)", "cannot be part of the primary key");
    // ON CONFLICT names one constraint; a conflict on another one is still an error (as in
    // SQLite and PostgreSQL)
    q(&db, "CREATE TABLE c (id INTEGER PRIMARY KEY, a INTEGER, u INTEGER UNIQUE); INSERT INTO c VALUES (1, 10, 100), (2, 20, 200)");
    q(&db, "INSERT INTO c VALUES (1, 11, 200) ON CONFLICT (id) DO UPDATE SET a = excluded.a");
    fails(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT (id) DO UPDATE SET a = excluded.a", "UNIQUE constraint failed: c.u");
    q(&db, "INSERT INTO c VALUES (3, 12, 200) ON CONFLICT (u) DO UPDATE SET a = excluded.a");
    assert_eq!(q(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT DO NOTHING"), vec![vec![i(0)]]);
    fails(&db, "INSERT INTO c VALUES (3, 11, 200) ON CONFLICT (id) DO NOTHING", "UNIQUE constraint failed: c.u");
    fails(&db, "INSERT INTO c VALUES (1, 11, 300) ON CONFLICT (u) DO NOTHING", "UNIQUE constraint failed: c.id");
    fails(&db, "INSERT INTO c VALUES (1, 1, 1) ON CONFLICT (a) DO NOTHING", "does not match any PRIMARY KEY or UNIQUE constraint");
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
    fails(&db, "INSERT INTO t VALUES (3, 'c'), (2, 'dup')", "UNIQUE constraint failed: t.id");
    fails(&db, "UPDATE t SET id = 2", "UNIQUE constraint failed: t.id");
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
    // blocks without an ORDER BY give their rows as they read them (a table: by primary key)
    assert_eq!(names("SELECT name FROM emp WHERE id = 3"), ["cy"]);
    assert_eq!(names("SELECT name FROM emp WHERE id = 99"), Vec::<String>::new());
    assert_eq!(names("SELECT name FROM emp LIMIT 2"), ["ann", "bo"]);
    assert_eq!(names("SELECT name FROM emp LIMIT 2 OFFSET 3"), ["di", "ed"]);
    assert_eq!(names("SELECT name FROM emp LIMIT 9 OFFSET 4"), ["ed"]);
    assert_eq!(names("SELECT name FROM emp LIMIT 0"), Vec::<String>::new());
    assert_eq!(names("SELECT name FROM emp WHERE salary < 100 LIMIT 2 OFFSET 1"), ["cy", "di"]);
    assert_eq!(names("SELECT DISTINCT dept FROM emp"), ["1", "2", "-"]);
    assert_eq!(names("SELECT DISTINCT dept FROM emp LIMIT 2"), ["1", "2"]);
    assert_eq!(names("SELECT DISTINCT dept FROM emp LIMIT 5 OFFSET 2"), ["-"]);
    assert_eq!(names("SELECT DISTINCT dept, salary >= 70 FROM emp WHERE dept IS NOT NULL"), ["1 true", "2 false", "2 true"]);
    assert_eq!(names("SELECT dept, count(*) FROM emp GROUP BY dept"), ["1 2", "2 2", "- 1"]);
    assert_eq!(names("SELECT DISTINCT d.name FROM emp e JOIN dept d ON d.id = e.dept"), ["eng", "ops"]);
    assert_eq!(names("SELECT e.name FROM emp e JOIN dept d ON d.id = e.dept LIMIT 1 OFFSET 2"), ["cy"]);
    // a subquery that reaches its table through a key whose bound comes from the outer row
    assert_eq!(names("SELECT name, (SELECT count(*) FROM emp q WHERE q.id < e.id) FROM emp e ORDER BY id"), ["ann 0", "bo 1", "cy 2", "di 3", "ed 4"]);
    assert_eq!(names("SELECT name FROM emp e WHERE (SELECT max(q.id) FROM emp q WHERE q.id = e.boss) >= 3"), ["di"]);
    assert_eq!(names("SELECT d.name, (SELECT group_concat(e.name) FROM emp e WHERE e.id BETWEEN d.id AND d.id + 1) FROM dept d ORDER BY d.id"), ["eng ann,bo", "ops bo,cy", "empty cy,di"]);
    let r = db.sql("SELECT name FROM emp WHERE salary > $1 AND name != $2 ORDER BY 1", &[Value::Float(65.0), t("ann")]).unwrap();
    assert_eq!(r[0].rows, vec![vec![t("bo")], vec![t("di")]]);
    assert_eq!(db.sql("SELECT e.name AS who, salary * 2 FROM emp e LIMIT 0", &[]).unwrap()[0].columns, vec!["who", "salary * 2"]);

    fails(&db, "SELECT nope FROM emp", "no such column: nope");
    fails(&db, "SELECT name FROM emp e JOIN dept d ON d.id = e.dept", "column name is ambiguous");
    // (a number beside a column of texts is its text, a text beside a column of numbers the
    // number it is, as in SQLite; a text that is none is greater than every number)
    assert!(q(&db, "SELECT name FROM emp WHERE name = 1").is_empty());
    assert!(q(&db, "SELECT name FROM emp WHERE id = 'x'").is_empty());
    assert_eq!(q(&db, "SELECT name FROM emp WHERE id = '2'"), vec![vec![t("bo")]]);
    fails(&db, "SELECT name FROM emp WHERE count(*) > 1", "is an aggregate and cannot be used here");
    // (a column that is no key: of the first row of the group, or of the one with the extreme)
    assert_eq!(q(&db, "SELECT name, count(*) FROM emp GROUP BY dept HAVING dept = 1"), vec![vec![t("ann"), i(2)]]);
    assert_eq!(q(&db, "SELECT name, min(salary) FROM emp"), vec![vec![t("ed"), f(50.0)]]);
    fails(&db, "SELECT sum(count(*)) FROM emp", "cannot be nested");
    assert_eq!(q(&db, "SELECT 1 / (id - 1) FROM emp WHERE id < 3 ORDER BY id"), vec![vec![Value::Null], vec![i(1)]]);
    assert_eq!(q(&db, "SELECT (SELECT id FROM emp ORDER BY id)"), vec![vec![i(1)]]);
    assert!(q(&db, "SELECT name FROM emp WHERE name").is_empty());
    assert_eq!(q(&db, "SELECT 9223372036854775807 + 1"), vec![vec![f(9.223_372_036_854_775_8e18)]]);
    fails(&db, "SELECT id FROM emp UNION SELECT id, name FROM emp", "1 and 2 columns");
    fails(&db, "SELECT * FROM emp e JOIN emp e ON 1 = 1", "appears twice in FROM");
    fails(&db, "INSERT INTO emp (nope) VALUES (1)", "table emp has no column named nope");
    // (as in SQLite, the last value a column is set to is the one it gets)
    db.sql("UPDATE emp SET name = 'x', name = 'y' WHERE id = 1", &[]).unwrap();
    assert_eq!(db.sql("SELECT name FROM emp WHERE id = 1", &[]).unwrap()[0].rows, vec![vec![Value::Text("y".into())]]);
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

    fails(&db, "INSERT INTO items VALUES (900, 'c1', 1, 's5')", "UNIQUE constraint failed: items.sku");
    fails(&db, "CREATE UNIQUE INDEX bad ON items (cat)", "UNIQUE constraint failed: items.cat");
    fails(&db, "CREATE INDEX items_sku ON items (cat)", "already exists");
    q(&db, "UPDATE items SET cat = 'zz' WHERE id = 3; DELETE FROM items WHERE id = 13");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(3)]]);
    assert_eq!(q(&db, probes[0]).len(), 18);
    // inside a transaction the index shows the transaction's rows
    q(&db, "BEGIN; INSERT INTO items VALUES (901, 'zz', 5, 's901'); DELETE FROM items WHERE id = 3");
    assert_eq!(q(&db, "SELECT id FROM items WHERE cat = 'zz'"), vec![vec![i(901)]]);
    assert_eq!(q(&db, "SELECT id FROM items WHERE sku = 's901'"), vec![vec![i(901)]]);
    fails(&db, "INSERT INTO items VALUES (902, 'zz', 5, 's901')", "UNIQUE constraint failed: items.sku");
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

    // a condition no missing row passes makes the LEFT JOIN a JOIN: it filters before the top k
    let joined = |kind: &str| run(&format!("SELECT r.chunk_id, m.cat FROM retrieve(mode => 'dense', vector => $1) r {kind} JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4"));
    assert_eq!(joined("LEFT").rows, joined("INNER").rows);
    assert_eq!(joined("LEFT").rows.len(), 4);

    let why = run("WHY NOT 'd00#1#0' SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert_eq!(why.rows[0][0], t("FILTER"));
    let why = run("WHY NOT 'd11#1#0' SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert_eq!(why.rows[0][0], t("CUTOFF"));
    let explain = run("EXPLAIN SELECT r.doc_id FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id WHERE m.cat = 'x' LIMIT 4");
    assert!(format!("{:?}", explain.rows[0][4]).contains("the joined tables allow 9 document(s)"), "{:?}", explain.rows[0][4]);

    for (sql, what) in [
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r LEFT JOIN meta m ON m.doc = r.doc_id WHERE m.cat IS NULL", "would filter after the top k"),
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.owner = r.year", "cannot be applied before the top k"),
        ("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r WHERE r.version > 0", "cannot be applied before the top k"),
        ("SELECT 1 FROM meta m JOIN retrieve(mode => 'dense', vector => $1) r ON m.doc = r.doc_id", "must be the first item in FROM"),
        ("SELECT m.cat, count(*) FROM retrieve(mode => 'dense', vector => $1) r JOIN meta m ON m.doc = r.doc_id GROUP BY m.cat", "put it in a subquery"),
    ] {
        let e = db.sql(sql, &query).unwrap_err().to_string();
        assert!(e.contains(what), "{sql}: {e}");
    }
    // (a number beside doc_id, a text, is compared as its text, as SQLite compares it)
    assert!(db.sql("SELECT 1 FROM retrieve(mode => 'dense', vector => $1) r WHERE r.doc_id = 5", &query).unwrap()[0].rows.is_empty());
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
        fails(&db, "INSERT INTO later VALUES ('b', 1.5)", "UNIQUE constraint failed: later.v");
        fails(&db, "SELECT * FROM gone", "no such table");
        let names: Vec<Value> = q(&db, "SELECT tables()").into_iter().map(|r| r[0].clone()).collect();
        assert_eq!(names, vec![t("later"), t("notes")]);
        // replayed, then checkpointed on close: the second pass reads it from the pages
        drop(db);
    }
}

fn rnd(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

/// What ORDER BY asks of two values of one column, written a second time: the engine's
/// answers are held to this.
fn model_cmp(a: &Value, b: &Value, desc: bool, nulls_first: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (Value::Null, Value::Null) => Equal,
        (Value::Null, _) => {
            if nulls_first {
                Less
            } else {
                Greater
            }
        }
        (_, Value::Null) => {
            if nulls_first {
                Greater
            } else {
                Less
            }
        }
        _ => {
            let o = match (a, b) {
                (Value::Int(x), Value::Int(y)) => x.cmp(y),
                (Value::Float(x), Value::Float(y)) => x.partial_cmp(y).unwrap(),
                (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
                other => panic!("{other:?}"),
            };
            if desc {
                o.reverse()
            } else {
                o
            }
        }
    }
}

/// A table of the ORDER BY test: its columns (the first one is different in every row), the
/// columns that take part in ORDER BY, and conditions to draw from.
struct Ordered {
    name: &'static str,
    cols: &'static [&'static str],
    wheres: fn(&mut u64) -> String,
}

/// Random `WHERE .. ORDER BY .. LIMIT .. OFFSET ..` over the table, each compared with the
/// rows that pass the condition (asked without an order), sorted here: by the keys, NULLs
/// first ascending and last descending unless said otherwise, and rows equal in every key by
/// primary key, the greater first when the last key is DESC.
fn check_order(db: &Database, tb: &Ordered, x: &mut u64, rounds: usize, what: &str) {
    // without a condition or an order a table is read by primary key
    let all = q(db, &format!("SELECT {} FROM {}", tb.cols.join(", "), tb.name));
    let name = |v: &Value| format!("{v:?}");
    for _ in 0..rounds {
        let cond = (tb.wheres)(x);
        let filter = if cond.is_empty() { String::new() } else { format!(" WHERE {cond}") };
        let passing: std::collections::HashSet<String> = q(db, &format!("SELECT {} FROM {}{filter}", tb.cols[0], tb.name)).iter().map(|r| name(&r[0])).collect();
        // one to three keys; a column at most once
        let mut keys: Vec<(usize, bool, Option<bool>)> = Vec::new();
        for _ in 0..[1, 1, 1, 2, 2, 3][(rnd(x) % 6) as usize] {
            let col = (rnd(x) % tb.cols.len() as u64) as usize;
            if keys.iter().all(|k| k.0 != col) {
                keys.push((col, rnd(x) % 2 == 0, [None, None, Some(true), Some(false)][(rnd(x) % 4) as usize]));
            }
        }
        let narrow = rnd(x) % 3 == 0;
        let by: Vec<String> = keys
            .iter()
            .map(|&(col, desc, nulls)| {
                // by name, by its place in the select list, or as an expression with the
                // column's value (which no key is matched against)
                let key = match rnd(x) % 6 {
                    0 if !narrow => (col + 1).to_string(),
                    1 => format!("coalesce({c}, {c})", c = tb.cols[col]),
                    _ => tb.cols[col].to_string(),
                };
                format!("{key}{}{}", if desc { " DESC" } else { "" }, nulls.map_or("", |f| if f { " NULLS FIRST" } else { " NULLS LAST" }))
            })
            .collect();
        let (limit, offset) = match rnd(x) % 9 {
            0 => (None, 0),
            8 => (None, (rnd(x) % 60) as usize),
            1 => (Some(0), 0),
            2 => (Some(1), 0),
            3 => (Some(3), (rnd(x) % 5) as usize),
            4 => (Some(10), 0),
            5 => (Some(25), (rnd(x) % 40) as usize),
            6 => (Some(200), (rnd(x) % 300) as usize),
            _ => (Some(5000), 2),
        };
        let tail = match (limit, offset) {
            (None, 0) => String::new(),
            (None, o) => format!(" OFFSET {o}"),
            (Some(l), 0) => format!(" LIMIT {l}"),
            (Some(l), o) => format!(" LIMIT {l} OFFSET {o}"),
        };
        let sql = format!("SELECT {} FROM {}{filter} ORDER BY {}{tail}", if narrow { tb.cols[0].to_string() } else { tb.cols.join(", ") }, tb.name, by.join(", "));
        let tie_desc = keys.last().unwrap().1;
        let mut expect: Vec<(usize, &Vec<Value>)> = all.iter().enumerate().filter(|(_, r)| passing.contains(&name(&r[0]))).collect();
        expect.sort_by(|(ra, a), (rb, b)| {
            let mut o = std::cmp::Ordering::Equal;
            for &(col, desc, nulls) in &keys {
                o = o.then_with(|| model_cmp(&a[col], &b[col], desc, nulls.unwrap_or(!desc)));
            }
            o.then_with(|| if tie_desc { rb.cmp(ra) } else { ra.cmp(rb) })
        });
        let expect: Vec<Vec<Value>> = expect.into_iter().skip(offset).take(limit.unwrap_or(usize::MAX)).map(|(_, r)| if narrow { vec![r[0].clone()] } else { r.clone() }).collect();
        assert_eq!(q(db, &sql), expect, "{what}: {sql}");
        // without an order: the rows the same query gives without LIMIT and OFFSET, cut here
        let plain = format!("SELECT {} FROM {}{filter}", tb.cols.join(", "), tb.name);
        let cut: Vec<Vec<Value>> = q(db, &plain).into_iter().skip(offset).take(limit.unwrap_or(usize::MAX)).collect();
        assert_eq!(q(db, &format!("{plain}{tail}")), cut, "{what}: {plain}{tail}");
    }
}

/// ORDER BY gives the same rows in the same order whichever way they are read: from the
/// table, along an index, forwards or from the end, with or without a LIMIT, from pages,
/// from changes not yet in them and from a transaction's own.
#[test]
fn order_by_answers_like_a_sort_whatever_the_path() {
    let db = db();
    q(
        &db,
        "CREATE TABLE ev (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c REAL, d INTEGER NOT NULL);
         CREATE TABLE pair (u INTEGER, g INTEGER, h TEXT, a INTEGER, b TEXT, PRIMARY KEY (g, h));
         CREATE TABLE heap (u INTEGER, a INTEGER, b TEXT)",
    );
    let mut x = 0x5eed_u64;
    let int = |x: &mut u64, nulls: u64, span: u64| if rnd(x) % nulls == 0 { N } else { i((rnd(x) % span) as i64 - 5) };
    let text = |x: &mut u64, nulls: u64| match rnd(x) % nulls {
        0 => N,
        1 => t(""),
        _ => t(&format!("s{}", rnd(x) % 12)),
    };
    let add = |x: &mut u64, from: i64, to: i64| {
        q(&db, "BEGIN");
        for n in from..to {
            let c = if rnd(x) % 8 == 0 { N } else { f((rnd(x) % 150) as f64 / 100.0 - 0.5) };
            db.sql("INSERT INTO ev VALUES ($1, $2, $3, $4, $5)", &[i(n * 3 - 600), int(x, 7, 30), text(x, 9), c, i((rnd(x) % 6) as i64)]).unwrap();
            db.sql("INSERT INTO pair VALUES ($1, $2, $3, $4, $5)", &[i(n), i((rnd(x) % 20) as i64 - 3), t(&format!("h{}", n * 7 % 10007)), int(x, 6, 25), text(x, 7)]).unwrap();
            db.sql("INSERT INTO heap VALUES ($1, $2, $3)", &[i(n), int(x, 5, 25), text(x, 8)]).unwrap();
        }
        q(&db, "COMMIT");
    };
    add(&mut x, 0, 1500);
    let tables = [
        Ordered {
            name: "ev",
            cols: &["id", "a", "b", "c", "d"],
            wheres: |x| {
                let k = (rnd(x) % 30) as i64 - 5;
                let s = format!("'s{}'", rnd(x) % 12);
                match rnd(x) % 22 {
                    0..=3 => String::new(),
                    4 => format!("a = {k}"),
                    5 => format!("a > {k}"),
                    6 => format!("a <= {k}"),
                    7 => format!("a BETWEEN {k} AND {}", k + 6),
                    8 => format!("b = {s}"),
                    9 => format!("b = {s} AND a >= {k}"),
                    10 => format!("b IN ({s}, 's3', 's11', 'none', '')"),
                    11 => format!("d = {}", rnd(x) % 6),
                    12 => format!("d = {} AND c > {}", rnd(x) % 6, (rnd(x) % 100) as f64 / 100.0 - 0.3),
                    13 => format!("id > {}", rnd(x) % 4000),
                    14 => format!("id BETWEEN {} AND {}", k * 20, k * 20 + (rnd(x) % 900) as i64),
                    15 => format!("id IN (3, 78, {}, {}, 99999)", (rnd(x) % 1500) * 3, k * 3),
                    16 => "a IS NULL".into(),
                    17 => "b IS NOT NULL AND c < 0.2".into(),
                    18 => format!("d = {} AND b = {s}", rnd(x) % 6),
                    19 => format!("a = {k} AND d < 3"),
                    20 => "c > 0.97".into(),
                    _ => format!("b > {s}"),
                }
            },
        },
        Ordered {
            name: "pair",
            cols: &["u", "g", "h", "a", "b"],
            wheres: |x| {
                let k = (rnd(x) % 20) as i64 - 3;
                match rnd(x) % 12 {
                    0..=2 => String::new(),
                    3 => format!("g = {k}"),
                    4 => format!("g = {k} AND h > 'h5'"),
                    5 => format!("g IN ({k}, 1, 9)"),
                    6 => format!("g >= {k}"),
                    7 => format!("a = {k}"),
                    8 => format!("b = 's{}'", rnd(x) % 12),
                    9 => format!("b = 's{}' AND g < {k}", rnd(x) % 12),
                    10 => format!("g = {k} AND h = 'h{}'", rnd(x) % 1700 * 7 % 10007),
                    _ => "a IS NULL AND b IS NULL".into(),
                }
            },
        },
        Ordered {
            name: "heap",
            cols: &["u", "a", "b", "rowid"],
            wheres: |x| {
                let k = (rnd(x) % 25) as i64 - 5;
                match rnd(x) % 10 {
                    0..=2 => String::new(),
                    3 => format!("a = {k}"),
                    4 => format!("a > {k}"),
                    5 => format!("b = 's{}'", rnd(x) % 12),
                    6 => format!("b = 's{}' AND a < {k}", rnd(x) % 12),
                    7 => format!("rowid > {}", rnd(x) % 1500),
                    8 => format!("rowid IN (5, {}, 70000)", rnd(x) % 1500),
                    _ => format!("u < {}", rnd(x) % 1500),
                }
            },
        },
    ];
    let check = |x: &mut u64, rounds: usize, what: &str| tables.iter().for_each(|tb| check_order(&db, tb, x, rounds, what));
    check(&mut x, 150, "no index");
    q(
        &db,
        "CREATE INDEX ev_a ON ev (a); CREATE INDEX ev_ba ON ev (b, a); CREATE INDEX ev_dc ON ev (d, c); CREATE INDEX ev_c ON ev (c);
         CREATE INDEX pair_a ON pair (a); CREATE INDEX pair_bg ON pair (b, g); CREATE UNIQUE INDEX pair_u ON pair (u);
         CREATE INDEX heap_a ON heap (a); CREATE INDEX heap_ba ON heap (b, a)",
    );
    check(&mut x, 400, "indexes");
    // the rows in pages, and changes over them
    q(&db, "CHECKPOINT");
    check(&mut x, 150, "pages");
    add(&mut x, 1500, 1700);
    q(
        &db,
        "DELETE FROM ev WHERE d = 2 AND a > 10; UPDATE ev SET a = NULL, b = 's4' WHERE id BETWEEN 300 AND 420; UPDATE ev SET c = c - 1 WHERE b = 's7';
         DELETE FROM pair WHERE g = 4; UPDATE pair SET b = NULL, a = 3 WHERE g = 7;
         DELETE FROM heap WHERE a = 3; UPDATE heap SET b = 's1' WHERE u < 60",
    );
    check(&mut x, 300, "pages and changes");
    // a transaction's own changes over both
    q(
        &db,
        "BEGIN; DELETE FROM ev WHERE id > 3600 OR a = 1; UPDATE ev SET a = 7, c = NULL WHERE d = 5; INSERT INTO ev VALUES (-9000, NULL, NULL, NULL, 0), (9000, 24, 's9', 0.5, 5), (601, 7, '', -0.25, 1);
         DELETE FROM pair WHERE a = 2; UPDATE pair SET a = a + 1 WHERE b = 's3'; INSERT INTO pair VALUES (-1, -3, '', NULL, NULL), (-2, 16, 'zz', 0, 's0');
         DELETE FROM heap WHERE b = 's5'; INSERT INTO heap VALUES (-1, NULL, 's11'), (-2, 19, NULL)",
    );
    check(&mut x, 300, "in a transaction");
    q(&db, "ROLLBACK");
    check(&mut x, 100, "after the rollback");
    q(&db, "CHECKPOINT");
    check(&mut x, 150, "pages again");
}

/// Where a key holds the order asked for, the rows are read in it and reading stops at the
/// LIMIT; where none does, only the rows wanted are kept while the others are read.
#[test]
fn order_by_with_a_limit_reads_no_more_than_it_needs() {
    let db = db();
    q(&db, "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL, created INTEGER, amount REAL, note TEXT)");
    q(&db, "BEGIN");
    for n in 0..12_000i64 {
        // created: 40 rows without one, the others two to a value; the rare note on the latest rows
        let created = if n % 300 == 7 { N } else { i(n / 2) };
        db.sql("INSERT INTO orders VALUES ($1, $2, $3, $4, $5)", &[i(n), i(n % 50), created, f((n * 37 % 1000) as f64 / 10.0), if n >= 11_990 { t("rare") } else { t("usual") }]).unwrap();
    }
    q(&db, "COMMIT; CREATE INDEX orders_created ON orders (created); CREATE INDEX orders_customer ON orders (customer, created)");
    let steps = |sql: &str| -> String { q(&db, &format!("EXPLAIN {sql}")).into_iter().map(|r| format!("{:?}", r[0])).collect::<Vec<_>>().join("\n") };
    let has = |sql: &str, parts: &[&str], not: &[&str]| {
        let s = steps(sql);
        for p in parts {
            assert!(s.contains(p), "{sql}: no {p:?} in\n{s}");
        }
        for p in not {
            assert!(!s.contains(p), "{sql}: {p:?} in\n{s}");
        }
    };
    let ids = |sql: &str| -> Vec<i64> {
        q(&db, sql)
            .iter()
            .map(|r| match r[0] {
                Value::Int(v) => v,
                _ => panic!("{sql}"),
            })
            .collect()
    };

    // a range of an index, in its order: fifty entries are read, not the 2,000 of the range
    let range = "SELECT id, amount FROM orders WHERE created BETWEEN 1000 AND 1999 ORDER BY created";
    has(&format!("{range} LIMIT 50"), &["orders: read by index orders_created (0 equal column(s) and a range)", "the order asked for: 50 read, nothing to sort"], &["sort:", "last entry"]);
    assert_eq!(ids(&format!("{range} LIMIT 4")), vec![2000, 2001, 2002, 2003]);
    has(&format!("{range} DESC LIMIT 50"), &["orders_created (0 equal column(s) and a range), from the last entry down", "50 read, nothing to sort"], &["sort:"]);
    assert_eq!(ids(&format!("{range} DESC LIMIT 4")), vec![3999, 3998, 3997, 3996]);
    assert_eq!(ids(&format!("{range} DESC LIMIT 3 OFFSET 2")), vec![3997, 3996, 3995]);
    // the rows before an OFFSET are passed over in the index, their rows are not read; with a
    // condition to check they are read, and no more than that
    has(&format!("{range} LIMIT 20 OFFSET 1000"), &["the order asked for: 1000 passed over, 20 read, nothing to sort"], &["sort:"]);
    assert_eq!(ids(&format!("{range} LIMIT 2 OFFSET 1000")), vec![3003, 3004]);
    has("SELECT id FROM orders WHERE amount >= 0 ORDER BY id DESC LIMIT 5 OFFSET 300", &["in the order of the primary key, from the last entry down", "300 passed over, 5 read"], &["sort:"]);
    assert_eq!(ids("SELECT id FROM orders WHERE amount >= 0 ORDER BY id DESC LIMIT 2 OFFSET 300"), vec![11699, 11698]);
    assert_eq!(ids("SELECT id FROM orders LIMIT 2 OFFSET 11997"), vec![11997, 11998]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY id OFFSET 11998"), vec![11998, 11999]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY id LIMIT 5 OFFSET 20000"), Vec::<i64>::new());
    // without a LIMIT every row of the range (seven of its 2,000 have no value), and still
    // nothing to sort
    has(range, &["1993 read, nothing to sort"], &["sort:"]);
    // equal columns first, then the order: the latest of one customer
    has("SELECT id FROM orders WHERE customer = 7 ORDER BY created DESC LIMIT 5", &["index orders_customer (1 equal column(s)), from the last entry down", "5 read, nothing to sort"], &["sort:"]);
    assert_eq!(ids("SELECT id FROM orders WHERE customer = 7 ORDER BY created DESC LIMIT 3"), vec![11957, 11907, 11857]);
    // ... and a column held to one value may be named in ORDER BY as well
    has("SELECT id FROM orders WHERE customer = 7 ORDER BY customer, created LIMIT 5", &["5 read, nothing to sort"], &["sort:"]);
    // a second key the index does not hold: the rows with the first value are read, and sorted
    has("SELECT id FROM orders WHERE customer = 8 ORDER BY created, amount DESC LIMIT 5", &["ordered by the first 1 of 2 ORDER BY key(s): 6 read", "sort: 5 row(s)"], &[]);
    // (customer 7 has forty rows without a value: they are one run, read to its end)
    has("SELECT id FROM orders WHERE customer = 7 ORDER BY created, amount DESC LIMIT 5", &["ordered by the first 1 of 2 ORDER BY key(s): 41 read", "sort: the first 5 of 40 row(s) kept"], &[]);
    assert_eq!(ids("SELECT id FROM orders WHERE customer = 7 ORDER BY created, amount DESC LIMIT 3"), vec![11107, 8107, 5107]);

    // no condition: the primary key and an index give their order, from either end
    has("SELECT id FROM orders ORDER BY id DESC LIMIT 3", &["orders: read in the order of the primary key, from the last entry down", "3 read, nothing to sort"], &["sort:", "full scan"]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY id DESC LIMIT 3"), vec![11999, 11998, 11997]);
    has("SELECT id FROM orders ORDER BY created DESC LIMIT 10", &["orders: read in the order of index orders_created, from the last entry down", "10 read, nothing to sort"], &["sort:", "full scan"]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY created DESC LIMIT 3"), vec![11999, 11998, 11997]);
    // NULLs at the other end than the index has them: they are read as a range of their own
    has("SELECT id FROM orders ORDER BY created NULLS LAST LIMIT 3", &["read in the order of index orders_created", "3 read, nothing to sort"], &["sort:"]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY created NULLS LAST LIMIT 3"), vec![0, 1, 2]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY created LIMIT 3"), vec![7, 307, 607]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY created DESC NULLS FIRST LIMIT 3"), vec![11707, 11407, 11107]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY created NULLS LAST LIMIT 3 OFFSET 11958"), vec![11998, 11999, 7]);
    // a condition that is no key is checked on the way
    has("SELECT id FROM orders WHERE amount > 99.5 ORDER BY created LIMIT 5", &["read in the order of index orders_created", "nothing to sort"], &["sort:", "given up"]);
    // ... unless it passes too few rows: then the table is read once, and five rows are kept
    let rare = "SELECT id FROM orders WHERE note = 'rare' ORDER BY created LIMIT 5";
    has(rare, &["read in the order of index orders_created", "given up after 1024 entries (only 0 row(s) of 5 found)", "orders: full scan (12000 rows)", "sort: the first 5 of 10 row(s) kept"], &[]);
    assert_eq!(ids(rare), vec![11990, 11991, 11992, 11993, 11994]);
    // more rows than following an index is worth, or no LIMIT at all
    has("SELECT id, amount FROM orders ORDER BY created LIMIT 5000", &["full scan (12000 rows)", "sort: the first 5000 of 12000 row(s) kept"], &["in the order of"]);
    has("SELECT id, amount FROM orders ORDER BY created", &["full scan (12000 rows)", "sort: 12000 row(s)"], &["in the order of"]);
    // ... but where the index holds all that is read, its rows are not looked up
    has("SELECT id FROM orders ORDER BY created", &["in the order of index orders_created, without the table", "12000 read, nothing to sort"], &["sort:", "full scan"]);
    has("SELECT customer, created, id FROM orders WHERE customer = 7 AND created > 10", &["read by index orders_customer (1 equal column(s) and a range), without the table"], &["full scan"]);
    assert_eq!(q(&db, "SELECT customer, created, id FROM orders WHERE customer = 7 AND created BETWEEN 70 AND 110"), vec![vec![i(7), i(78), i(157)], vec![i(7), i(103), i(207)]]);
    has("SELECT max(customer), count(created) FROM orders", &["orders: full scan of index orders_customer (12000 rows), without the table"], &[]);
    assert_eq!(q(&db, "SELECT max(customer), count(created) FROM orders"), vec![vec![i(49), i(11_960)]]);
    has("SELECT count(*) FROM orders", &["the table knows how many rows it has (12000)"], &["scan"]);
    // no key holds the order: every row is read, ten are kept
    has("SELECT id FROM orders ORDER BY amount DESC, id LIMIT 10", &["full scan (12000 rows)", "sort: the first 10 of 12000 row(s) kept"], &[]);
    assert_eq!(ids("SELECT id FROM orders ORDER BY amount DESC, id LIMIT 3"), vec![27, 1027, 2027]);
    // joins and groups keep the first rows as well
    has("SELECT customer, count(*) FROM orders GROUP BY customer ORDER BY 2 DESC, 1 LIMIT 3", &["sort: the first 3 of 50 row(s) kept"], &[]);
    has("SELECT a.id FROM orders a JOIN orders b ON b.id = a.id + 1 WHERE a.id < 500 ORDER BY b.amount LIMIT 4", &["sort: the first 4 of 500 row(s) kept"], &[]);
    // a LIMIT that cannot be reached is no trouble
    assert_eq!(ids("SELECT id FROM orders WHERE customer = 7 ORDER BY amount LIMIT 9223372036854775807").len(), 240);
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
    for sql in ["SELECT ? + $1", "SELECT $1 + ?", "SELECT ? + :a"] {
        assert!(db.sql(sql, &[i(1)]).unwrap_err().to_string().contains("in one way"), "{sql}");
    }
    // a name is one place wherever it stands
    assert_eq!(db.sql("SELECT :a + :b + :a", &[i(1), i(5)]).unwrap().pop().unwrap().rows, vec![vec![i(7)]]);
    assert_eq!(crate::sql::parameters("SELECT :a + @b + $c + :a; SELECT :d").unwrap(), crate::sql::Parameters { names: ["a", "b", "c", "d"].map(String::from).to_vec(), count: 4 });
    assert_eq!(crate::sql::parameters("SELECT $3").unwrap().count, 3);
    assert!(db.sql("SELECT ?, ?", &[i(1)]).unwrap_err().to_string().contains("parameter $2 is not bound"));
    // inside a string it is a character
    assert_eq!(db.sql("SELECT 'why?' || ?", &[t("!")]).unwrap().pop().unwrap().rows, vec![vec![t("why?!")]]);
}

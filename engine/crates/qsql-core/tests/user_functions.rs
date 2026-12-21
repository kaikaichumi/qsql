//! Aggregates and collations a program gives to SQL (`create_aggregate`, `create_collation`):
//! that they work wherever a built-in one does, that what they fail with fails the statement,
//! and that a plan kept for a statement does not keep them (what is taken back or given anew
//! counts at once). The comparisons with SQLite itself are those of the Python package
//! (engine/crates/qsql-py/tests/test_dbapi2.py), which runs the same statements on `sqlite3`.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use qsql_core::sql::{Accumulator, Aggregate, AggregateFn, CollationFn};
use qsql_core::store::io::{Io, MemIo};
use qsql_core::*;

fn db() -> Database {
    let io: Arc<dyn Io> = Arc::new(MemIo::new());
    let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
    Database::create_with("user.qsql", schema, Options { io: Some(io), ..Options::default() }).unwrap()
}

fn q(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.sql(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows
}

fn shown(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => (*b as i64).to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Text(t) => t.clone(),
        v => format!("{v:?}"),
    }
}

/// The rows as one line each: their values separated by a space, NULL as NULL.
fn lines(db: &Database, sql: &str) -> Vec<String> {
    q(db, sql).iter().map(|r| r.iter().map(shown).collect::<Vec<_>>().join(" ")).collect()
}

fn fails(db: &Database, sql: &str, what: &str) {
    match db.sql(sql, &[]) {
        Ok(r) => panic!("{sql}: expected an error with {what:?}, got {:?}", r.last().map(|r| &r.rows)),
        Err(e) => assert!(e.to_string().contains(what), "{sql}: {e}"),
    }
}

/// What the calls of the aggregates of a test were, in order.
type Log = Arc<Mutex<Vec<String>>>;

/// The texts of its rows joined by commas; with `inverse` a window function. Its calls are
/// logged; a row whose first value is 'fail' makes `step` fail.
struct Joined {
    window: bool,
    log: Log,
    made: Arc<AtomicUsize>,
}

struct JoinedGroup {
    rows: Vec<String>,
    log: Log,
}

impl Aggregate for Joined {
    fn start(&self) -> Box<dyn Accumulator> {
        self.made.fetch_add(1, AtomicOrdering::Relaxed);
        Box::new(JoinedGroup { rows: Vec::new(), log: self.log.clone() })
    }

    fn window(&self) -> bool {
        self.window
    }
}

fn text_of(args: &[Value]) -> String {
    args.iter().map(shown).collect::<Vec<_>>().join("+")
}

impl Accumulator for JoinedGroup {
    fn step(&mut self, args: &[Value]) -> Result<()> {
        let t = text_of(args);
        self.log.lock().unwrap().push(format!("s{t}"));
        if t == "fail" {
            return Err(Error::Constraint("it failed".into()));
        }
        self.rows.push(t);
        Ok(())
    }

    fn inverse(&mut self, args: &[Value]) -> Result<()> {
        let t = text_of(args);
        self.log.lock().unwrap().push(format!("i{t}"));
        // (the first row is the one a frame lets go of first)
        assert_eq!(self.rows.first(), Some(&t), "inverse of a row that is not the first");
        self.rows.remove(0);
        Ok(())
    }

    fn value(&mut self) -> Result<Value> {
        self.log.lock().unwrap().push("v".into());
        Ok(Value::Text(self.rows.join(",")))
    }

    fn finish(&mut self) -> Result<Value> {
        self.log.lock().unwrap().push("f".into());
        Ok(if self.rows.is_empty() { Value::Null } else { Value::Text(self.rows.join(",")) })
    }
}

fn joined(window: bool) -> (AggregateFn, Log, Arc<AtomicUsize>) {
    let (log, made) = (Log::default(), Arc::new(AtomicUsize::new(0)));
    (Arc::new(Joined { window, log: log.clone(), made: made.clone() }), log, made)
}

fn table(db: &Database) {
    db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, g TEXT, v TEXT, n INTEGER)", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (1, 'x', 'b', 2), (2, 'y', 'a', 1), (3, 'x', 'c', NULL), (4, 'y', 'a', 5), (5, 'x', NULL, 3)", &[]).unwrap();
}

#[test]
fn an_aggregate_runs_wherever_a_built_in_one_does() {
    let db = db();
    table(&db);
    let (agg, _, _) = joined(false);
    db.create_aggregate("joined", Some(1), Some(agg)).unwrap();
    // GROUP BY, HAVING, ORDER BY by it, in the order the rows are read
    assert_eq!(lines(&db, "SELECT g, joined(v) FROM t GROUP BY g HAVING joined(v) <> 'a' ORDER BY joined(v) DESC"), ["x b,c,NULL", "y a,a"]);
    // DISTINCT, ORDER BY inside the call, FILTER
    assert_eq!(lines(&db, "SELECT joined(DISTINCT v) FROM t"), ["b,a,c,NULL"]);
    assert_eq!(lines(&db, "SELECT joined(v ORDER BY v DESC NULLS LAST) FROM t"), ["c,b,a,a,NULL"]);
    assert_eq!(lines(&db, "SELECT joined(v) FILTER (WHERE n > 1) FROM t"), ["b,a,NULL"]);
    // no rows: it is asked for its result all the same
    assert_eq!(lines(&db, "SELECT joined(v) FROM t WHERE id > 9"), ["NULL"]);
    // in a subquery, a view, a trigger
    assert_eq!(lines(&db, "SELECT id, (SELECT joined(v) FROM t AS u WHERE u.g = t.g AND u.id <= t.id) FROM t ORDER BY id"), ["1 b", "2 a", "3 b,c", "4 a,a", "5 b,c,NULL"]);
    db.sql("CREATE VIEW per_g AS SELECT g, joined(v) AS j FROM t GROUP BY g", &[]).unwrap();
    assert_eq!(lines(&db, "SELECT j FROM per_g WHERE g = 'x'"), ["b,c,NULL"]);
    db.sql("CREATE TABLE seen (j TEXT); CREATE TRIGGER t_seen AFTER INSERT ON t BEGIN INSERT INTO seen SELECT joined(v) FROM t WHERE g = NEW.g; END", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (6, 'y', 'z', 0)", &[]).unwrap();
    assert_eq!(lines(&db, "SELECT j FROM seen"), ["a,a,z"]);
    // a number of arguments it was not given for
    fails(&db, "SELECT joined(v, g) FROM t", "wrong number of arguments to function joined()");
    fails(&db, "SELECT joined(*) FROM t", "wrong number of arguments to function joined()");
    // nested, and where no aggregate stands
    fails(&db, "SELECT joined(joined(v)) FROM t", "cannot be nested");
    fails(&db, "SELECT id FROM t WHERE joined(v) = 'a'", "cannot be used here");

    // any number of arguments; `*` gives none
    let (any, _, _) = joined(false);
    db.create_aggregate("joined_any", None, Some(any)).unwrap();
    assert_eq!(lines(&db, "SELECT joined_any(id, g), joined_any(*) FROM t WHERE id < 3"), ["1+x,2+y ,"]);
    // it goes before a built-in aggregate of its name
    let (count, _, _) = joined(false);
    db.create_aggregate("count", Some(1), Some(count)).unwrap();
    assert_eq!(lines(&db, "SELECT count(g), count(*) FROM t WHERE id < 3"), ["x,y 2"]);
}

#[test]
fn an_aggregate_over_a_window_is_called_as_sqlite_calls_it() {
    let db = db();
    db.sql("CREATE TABLE r (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)", &[]).unwrap();
    db.sql("INSERT INTO r VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 2, 'c'), (4, 4, 'd'), (5, 7, 'e')", &[]).unwrap();
    let (agg, log, _) = joined(true);
    db.create_aggregate("w", Some(1), Some(agg)).unwrap();
    let run = |sql: &str| {
        log.lock().unwrap().clear();
        let out = lines(&db, sql);
        (out, log.lock().unwrap().join(" "))
    };
    // a frame that moves: inverse for what leaves it, step for what comes, then value
    let (out, calls) = run("SELECT w(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM r ORDER BY id");
    assert_eq!(out, ["a,b", "a,b,c", "b,c,d", "c,d,e", "d,e"]);
    assert_eq!(calls, "sa sb v sc v ia sd v ib se v ic v f");
    // a frame that only grows needs no inverse
    let (out, calls) = run("SELECT w(v) OVER (ORDER BY k) FROM r ORDER BY id");
    assert_eq!(out, ["a", "a,b,c", "a,b,c", "a,b,c,d", "a,b,c,d,e"]);
    assert_eq!(calls, "sa v sb sc v v sd v se v f");
    // RANGE and GROUPS frames, partitions, FILTER
    assert_eq!(run("SELECT w(v) OVER (ORDER BY k RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM r ORDER BY id").0, ["a", "a,b,c", "a,b,c", "d", "e"]);
    assert_eq!(run("SELECT w(v) OVER (ORDER BY k GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM r ORDER BY id").0, ["a", "a,b,c", "a,b,c", "b,c,d", "d,e"]);
    assert_eq!(run("SELECT w(v) OVER (PARTITION BY k % 2 ORDER BY id) FROM r ORDER BY id").0, ["a", "b", "b,c", "b,c,d", "a,e"]);
    assert_eq!(run("SELECT w(v) FILTER (WHERE id <> 3) OVER (ORDER BY id ROWS 1 PRECEDING) FROM r ORDER BY id").0, ["a", "a,b", "b", "d", "d,e"]);
    // EXCLUDE: every row's frame anew, its result the one `finish` gives
    let (out, calls) = run("SELECT w(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM r ORDER BY id");
    assert_eq!(out, ["b", "a,c", "b,d", "c,e", "d"]);
    assert_eq!(calls, "sb f sa sc f sb sd f sc se f sd f");
    // without OVER it is an aggregate
    assert_eq!(run("SELECT w(v) FROM r").0, ["a,b,c,d,e"]);
    // a frame empty at first is asked for its value all the same
    assert_eq!(run("SELECT w(v) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) FROM r ORDER BY id").0, ["", "a", "a,b", "b,c", "c,d"]);

    // one without value and inverse is refused over a window, as is a scalar function
    let (plain, _, _) = joined(false);
    db.create_aggregate("p", Some(1), Some(plain)).unwrap();
    fails(&db, "SELECT p(v) OVER () FROM r", "p() may not be used as a window function");
    db.create_function("s", Some(1), Some(Arc::new(|a: &[Value]| Ok(a[0].clone())))).unwrap();
    fails(&db, "SELECT s(v) OVER () FROM r", "s() may not be used as a window function");
}

#[test]
fn what_an_aggregate_fails_with_fails_the_statement() {
    let db = db();
    table(&db);
    let (agg, _, _) = joined(true);
    db.create_aggregate("joined", Some(1), Some(agg)).unwrap();
    db.sql("INSERT INTO t VALUES (9, 'z', 'fail', 0)", &[]).unwrap();
    fails(&db, "SELECT g, joined(v) FROM t GROUP BY g", "joined(): it failed");
    fails(&db, "SELECT joined(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM t", "joined(): it failed");
    assert_eq!(lines(&db, "SELECT joined(v) FROM t WHERE g = 'y'"), ["a,a"]);
}

#[test]
fn a_kept_plan_keeps_no_aggregate_and_no_collation() {
    let db = db();
    table(&db);
    let (agg, _, made) = joined(false);
    let weak = Arc::downgrade(&agg);
    db.create_aggregate("joined", Some(1), Some(agg)).unwrap();
    let sql = "SELECT joined(v) FROM t WHERE g = 'y'";
    assert_eq!(lines(&db, sql), ["a,a"]);
    assert_eq!(lines(&db, sql), ["a,a"]);
    assert_eq!(made.load(AtomicOrdering::Relaxed), 2);
    // given anew: the next run of the same text calls the new one
    let (other, _, made_other) = joined(false);
    db.create_aggregate("joined", Some(1), Some(other)).unwrap();
    assert!(weak.upgrade().is_none(), "the plan kept the aggregate taken back");
    assert_eq!(lines(&db, sql), ["a,a"]);
    assert_eq!(made_other.load(AtomicOrdering::Relaxed), 1);
    // taken back: gone at once
    db.create_aggregate("joined", Some(1), None).unwrap();
    fails(&db, sql, "unknown function joined()");
    // a function of the name takes its place, as in SQLite
    db.create_function("joined", Some(1), Some(Arc::new(|a: &[Value]| Ok(a[0].clone())))).unwrap();
    assert_eq!(lines(&db, sql), ["a", "a"]);

    let rev: CollationFn = Arc::new(|a: &str, b: &str| Ok(b.cmp(a)));
    let weak = Arc::downgrade(&rev);
    db.create_collation("rev", Some(rev)).unwrap();
    let sql = "SELECT v FROM t WHERE v IS NOT NULL ORDER BY v COLLATE rev, id";
    assert_eq!(lines(&db, sql), ["c", "b", "a", "a"]);
    db.create_collation("rev", Some(Arc::new(|a: &str, b: &str| Ok(a.cmp(b))))).unwrap();
    assert!(weak.upgrade().is_none(), "the plan kept the collation taken back");
    assert_eq!(lines(&db, sql), ["a", "a", "b", "c"]);
    db.create_collation("REV", None).unwrap();
    fails(&db, sql, "no such collation sequence: rev");
}

/// Texts by their length, then as they are: 'zz' and 'aa' are not equal, but 'bb' COLLATE len
/// < 'aaa'.
fn by_length() -> CollationFn {
    Arc::new(|a: &str, b: &str| Ok(a.len().cmp(&b.len())))
}

#[test]
fn a_collation_of_a_program_compares_sorts_and_groups() {
    let db = db();
    db.create_collation("len", Some(by_length())).unwrap();
    db.create_collation("rev", Some(Arc::new(|a: &str, b: &str| Ok(b.cmp(a))))).unwrap();
    db.sql("CREATE TABLE w (id INTEGER PRIMARY KEY, t TEXT, x)", &[]).unwrap();
    db.sql("INSERT INTO w VALUES (1, 'aa', 'aa'), (2, 'b', 1), (3, 'ccc', 'zz'), (4, 'dd', NULL), (5, NULL, x'00'), (6, 'e', 'e')", &[]).unwrap();
    db.sql("CREATE INDEX w_t ON w (t)", &[]).unwrap();
    let ids = |sql: &str| lines(&db, sql).join(" ");
    // comparisons; no index serves them (by its order 'zz' would find nothing)
    assert_eq!(ids("SELECT id FROM w WHERE t = 'zz' COLLATE len ORDER BY id"), "1 4");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len < 'zz' ORDER BY id"), "2 6");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len >= 'zz' ORDER BY id"), "1 3 4");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len BETWEEN 'z' AND 'zz' ORDER BY id"), "1 2 4 6");
    assert_eq!(ids("SELECT id FROM w WHERE t <> 'zz' COLLATE len ORDER BY id"), "2 3 6");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len IN ('q', 'qqq') ORDER BY id"), "2 3 6");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len NOT IN ('q', 'qqq') ORDER BY id"), "1 4");
    assert_eq!(ids("SELECT id FROM w WHERE t COLLATE len IN (SELECT 'x' UNION SELECT 'xxx') ORDER BY id"), "2 3 6");
    assert_eq!(ids("SELECT id FROM w WHERE x IN (SELECT t COLLATE len FROM w WHERE id = 1) ORDER BY id"), "1 3");
    assert_eq!(ids("SELECT id, t IS 'qq' COLLATE len FROM w ORDER BY id"), "1 1 2 0 3 0 4 1 5 0 6 0");
    assert_eq!(ids("SELECT id, CASE t COLLATE len WHEN 'q' THEN 'one' WHEN 'qq' THEN 'two' ELSE '-' END FROM w ORDER BY id"), "1 two 2 one 3 - 4 two 5 - 6 one");
    assert_eq!(ids("SELECT id, nullif(t COLLATE len, 'q') FROM w ORDER BY id"), "1 aa 2 NULL 3 ccc 4 dd 5 NULL 6 NULL");
    // what is not a text compares as without a collation; a column of any type compares loosely
    assert_eq!(ids("SELECT id FROM w WHERE x COLLATE len > 'q' ORDER BY id"), "1 3 5");
    assert_eq!(ids("SELECT 2 < 'a' COLLATE len, x'00' > 'aaaa' COLLATE len, 'b' COLLATE rev < 'a'"), "1 1 1");
    // ORDER BY (an index of the column gives no order of it), also DESC and of several queries
    assert_eq!(ids("SELECT id FROM w ORDER BY t COLLATE rev"), "5 6 4 3 2 1");
    assert_eq!(ids("SELECT id FROM w WHERE t IS NOT NULL ORDER BY t COLLATE len DESC, id"), "3 1 4 2 6");
    assert_eq!(ids("SELECT t FROM w WHERE id < 3 UNION ALL SELECT 'c' ORDER BY 1 COLLATE rev"), "c b aa");
    // GROUP BY, DISTINCT, the set operations, count(DISTINCT), min() and max()
    assert_eq!(ids("SELECT count(*), min(id) FROM w WHERE t IS NOT NULL GROUP BY t COLLATE len ORDER BY 2"), "2 1 2 2 1 3");
    assert_eq!(ids("SELECT count(*) FROM (SELECT DISTINCT t COLLATE len FROM w)"), "4");
    assert_eq!(ids("SELECT count(*) FROM (SELECT t COLLATE len FROM w UNION SELECT 'qq')"), "4");
    assert_eq!(ids("SELECT count(*) FROM (SELECT t COLLATE len FROM w INTERSECT SELECT 'qq')"), "1");
    assert_eq!(ids("SELECT count(*) FROM (SELECT t COLLATE len FROM w EXCEPT SELECT 'q')"), "3");
    assert_eq!(ids("SELECT count(DISTINCT t COLLATE len), min(t COLLATE rev), max(t COLLATE rev), min(t COLLATE len), max(t COLLATE len) FROM w"), "3 e aa b ccc");
    assert_eq!(ids("SELECT min('aa', 'b' COLLATE len), max('b', 'aa' COLLATE rev)"), "b aa");
    // windows: by partitions and orders under it
    assert_eq!(ids("SELECT id, count(*) OVER (PARTITION BY t COLLATE len) FROM w ORDER BY id"), "1 2 2 2 3 1 4 2 5 1 6 2");
    assert_eq!(ids("SELECT id, rank() OVER (ORDER BY t COLLATE len) FROM w ORDER BY id"), "1 4 2 2 3 6 4 4 5 1 6 2");
    // a view, a subquery in FROM: the column keeps the collation
    db.sql("CREATE VIEW wl AS SELECT id, t COLLATE len AS t FROM w", &[]).unwrap();
    assert_eq!(ids("SELECT id FROM wl WHERE t = 'qq' ORDER BY id"), "1 4");
    assert_eq!(ids("SELECT id FROM (SELECT id, t COLLATE rev AS t FROM w) WHERE t > 'b' ORDER BY id"), "1");
    // a scalar subquery's value has none, as in SQLite
    assert_eq!(ids("SELECT count(*) FROM w WHERE t = (SELECT 'qq' COLLATE len)"), "0");
}

#[test]
fn a_collation_that_contradicts_itself_breaks_no_sort() {
    let db = db();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    // always "greater": no order is like that
    db.create_collation("odd", Some(Arc::new(move |_: &str, _: &str| {
        seen.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Ordering::Greater)
    })))
    .unwrap();
    db.sql("CREATE TABLE s (v TEXT)", &[]).unwrap();
    let values: Vec<Vec<Value>> = (0..2000).map(|i| vec![Value::Text(format!("v{}", (i * 7919) % 2000))]).collect();
    db.sql_many(None, "INSERT INTO s VALUES ($1)", &values).unwrap();
    let rows = q(&db, "SELECT v FROM s ORDER BY v COLLATE odd");
    assert_eq!(rows.len(), 2000);
    assert_eq!(q(&db, "SELECT count(*) FROM (SELECT DISTINCT v COLLATE odd FROM s)"), [[Value::Int(2000)]]);
    let w = q(&db, "SELECT max(v COLLATE odd), count(*) OVER (ORDER BY v COLLATE odd) FROM s GROUP BY v COLLATE odd");
    assert_eq!(w.len(), 2000);
    // each text is placed once with some log2(n) calls, not compared again and again
    assert!(calls.load(AtomicOrdering::Relaxed) < 2000 * 12 * 3, "{} calls", calls.load(AtomicOrdering::Relaxed));
}

#[test]
fn what_a_collation_fails_with_fails_the_statement() {
    let db = db();
    db.create_collation("bad", Some(Arc::new(|a: &str, b: &str| if a == "x" || b == "x" { Err(Error::Constraint("no x".into())) } else { Ok(Ordering::Equal) }))).unwrap();
    fails(&db, "SELECT 'x' < 'y' COLLATE bad", "no x");
    assert_eq!(lines(&db, "SELECT 'y' < 'z' COLLATE bad"), ["0"]);
    // the next statement starts afresh
    assert_eq!(lines(&db, "SELECT 1"), ["1"]);
}

#[test]
fn a_column_or_an_index_keeps_binary_or_nocase() {
    let db = db();
    db.create_collation("rev", Some(Arc::new(|a: &str, b: &str| Ok(b.cmp(a))))).unwrap();
    fails(&db, "CREATE TABLE c (a TEXT COLLATE rev)", "a column can be declared COLLATE BINARY or NOCASE only: COLLATE rev would need another file format");
    fails(&db, "CREATE TABLE c (a TEXT COLLATE RTRIM)", "COLLATE RTRIM would need another file format");
    fails(&db, "CREATE TABLE c (a TEXT COLLATE nope)", "no such collation sequence: nope");
    fails(&db, "CREATE TABLE c (a TEXT, UNIQUE (a COLLATE rev))", "a key compares by the collations of its columns");
    db.sql("CREATE TABLE c (a TEXT COLLATE NOCASE, b TEXT)", &[]).unwrap();
    fails(&db, "ALTER TABLE c ADD COLUMN d TEXT COLLATE rev", "COLLATE rev would need another file format");
    fails(&db, "CREATE INDEX c_b ON c (b COLLATE rev)", "an index can be declared COLLATE BINARY or NOCASE only");
    fails(&db, "CREATE INDEX c_b ON c (lower(b) COLLATE Nope)", "no such collation sequence: Nope");
    fails(&db, "CREATE TABLE d (a TEXT CHECK (a > 'x' COLLATE rev))", "a CHECK constraint, a generated column and an index compare by BINARY, NOCASE or RTRIM only");
    db.sql("CREATE TABLE e (a TEXT CHECK (a <> 'x' COLLATE RTRIM))", &[]).unwrap();
    fails(&db, "INSERT INTO e VALUES ('x  ')", "CHECK constraint failed");

    // a program's NOCASE takes the place of the one of the columns declared so, as in SQLite
    db.sql("INSERT INTO c VALUES ('a', 'a'), ('B', 'B'), ('c', 'c')", &[]).unwrap();
    assert_eq!(lines(&db, "SELECT a FROM c ORDER BY a"), ["a", "B", "c"]);
    db.create_collation("NOCASE", Some(Arc::new(|a: &str, b: &str| Ok(b.cmp(a))))).unwrap();
    assert_eq!(lines(&db, "SELECT a FROM c ORDER BY a"), ["c", "a", "B"]);
    assert_eq!(lines(&db, "SELECT b FROM c ORDER BY b COLLATE nocase"), ["c", "a", "B"]);
    assert_eq!(lines(&db, "SELECT a FROM c WHERE a > 'B' ORDER BY a"), [] as [&str; 0]);
    db.create_collation("nocase", None).unwrap();
    assert_eq!(lines(&db, "SELECT a FROM c WHERE a > 'B' ORDER BY a"), ["c"]);
}

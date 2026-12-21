"""What a program written for SQLite finds in Qsql: the same statements sent to both.

    python -X utf8 sqlite_compat.py [--failed] [--json OUT.json] [GROUP ...]

Needs the `qsql` package under test and the standard library (the cases of SQLAlchemy and
pandas are skipped where those are not installed). Every case is a small script of
statements; the last one's rows are compared, as a list where it orders them and as a
multiset otherwise. A statement that begins with `!` must be refused. A case ends as

    same       Qsql answers what SQLite answers
    refused    Qsql says it cannot: a message, never a wrong answer
    differs    both answer, differently: a defect
    meant      differs or is refused on purpose, for the reason the case gives

ROADMAP.md counts its progress by this list: a feature is there when its cases say `same`.
The cases are ordinary things programs and tutorials do, not SQLite's corners.
"""
import argparse
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from collections import Counter

import qsql
from qsql import dbapi2

EMP = [
    "CREATE TABLE emp (id INTEGER PRIMARY KEY, name TEXT NOT NULL, dept TEXT, salary INTEGER, hired TEXT)",
    "INSERT INTO emp VALUES (1,'amy','hr',300,'2021-03-01'),(2,'bob','hr',250,'2022-07-15'),(3,'carol','it',500,'2020-01-10'),(4,'dave','it',500,'2023-05-05'),(5,'erin',NULL,NULL,'2024-02-29')",
    "CREATE TABLE dept (code TEXT PRIMARY KEY, title TEXT)",
    "INSERT INTO dept VALUES ('hr','People'),('it','Systems'),('fin','Finance')",
]
TREE = [
    "CREATE TABLE node (id INTEGER PRIMARY KEY, parent INTEGER, label TEXT)",
    "INSERT INTO node VALUES (1,NULL,'root'),(2,1,'a'),(3,1,'b'),(4,2,'a1'),(5,4,'a11')",
]
KEYS = ["PRAGMA foreign_keys = ON", "CREATE TABLE p (id INTEGER PRIMARY KEY)"]


def s(*steps, base=EMP, **more):
    return dict(steps=[*base, *steps], **more)


CASES = {
    "query": {
        "view": s("CREATE VIEW v AS SELECT dept, count(*) AS n FROM emp GROUP BY dept", "SELECT * FROM v WHERE n > 1 ORDER BY dept"),
        "view with named columns": s("CREATE VIEW v (d, n) AS SELECT dept, count(*) FROM emp GROUP BY dept", "SELECT d FROM v ORDER BY d"),
        "temporary view": s("CREATE TEMP VIEW v AS SELECT name FROM emp", "SELECT count(*) FROM v"),
        "view dropped": s("CREATE VIEW v AS SELECT 1 AS x", "DROP VIEW v", "DROP VIEW IF EXISTS v", "SELECT 1"),
        "view of a view in a join": s("CREATE VIEW a AS SELECT * FROM emp WHERE salary > 260", "CREATE VIEW b AS SELECT dept, max(salary) AS top FROM a GROUP BY dept", "SELECT d.title, b.top FROM dept d JOIN b ON b.dept = d.code ORDER BY 1"),
        "recursive WITH": s("WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 10) SELECT sum(n) FROM c"),
        "recursive WITH over a tree": s("WITH RECURSIVE sub AS (SELECT id, label, 0 AS depth FROM node WHERE id = 2 UNION ALL SELECT n.id, n.label, sub.depth + 1 FROM node n JOIN sub ON n.parent = sub.id) SELECT label, depth FROM sub ORDER BY depth", base=TREE),
        "recursive WITH and UNION": s("WITH RECURSIVE r(x) AS (SELECT 1 UNION SELECT (x * 3) % 7 FROM r) SELECT x FROM r ORDER BY x"),
        "WITH and named columns": s("WITH c(a, b) AS (SELECT name, salary FROM emp) SELECT a FROM c WHERE b > 260 ORDER BY a"),
        "WITH MATERIALIZED": s("WITH c AS MATERIALIZED (SELECT name FROM emp) SELECT count(*) FROM c"),
        "WITH before INSERT": s("WITH c AS (SELECT 9 AS id, 'zed' AS name) INSERT INTO emp (id, name) SELECT id, name FROM c", "SELECT name FROM emp WHERE id = 9"),
        "WITH before UPDATE": s("WITH m AS (SELECT max(salary) AS top FROM emp) UPDATE emp SET salary = (SELECT top FROM m) WHERE id = 1", "SELECT salary FROM emp WHERE id = 1"),
        "WITH before DELETE": s("WITH m AS (SELECT id FROM emp WHERE dept = 'hr') DELETE FROM emp WHERE id IN (SELECT id FROM m)", "SELECT count(*) FROM emp"),
        "window: row_number": s("SELECT name, row_number() OVER (PARTITION BY dept ORDER BY salary DESC, id) AS r FROM emp ORDER BY id"),
        "window: rank, dense_rank": s("SELECT name, rank() OVER (ORDER BY salary DESC), dense_rank() OVER (ORDER BY salary DESC) FROM emp ORDER BY id"),
        "window: running sum": s("SELECT id, sum(salary) OVER (ORDER BY id) FROM emp ORDER BY id"),
        "window: lag, lead": s("SELECT id, lag(name) OVER (ORDER BY id), lead(name, 2, '-') OVER (ORDER BY id) FROM emp ORDER BY id"),
        "window: frame": s("SELECT id, avg(salary) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM emp ORDER BY id"),
        "window: named": s("SELECT id, count(*) OVER w, first_value(name) OVER w FROM emp WINDOW w AS (PARTITION BY dept ORDER BY id) ORDER BY id"),
        "window: share of a total": s("SELECT name, salary * 100 / sum(salary) OVER () FROM emp WHERE salary IS NOT NULL ORDER BY id"),
        "window: ntile": s("SELECT id, ntile(2) OVER (ORDER BY id) FROM emp ORDER BY id"),
        "window: over groups": s("SELECT dept, sum(salary), rank() OVER (ORDER BY sum(salary) DESC) FROM emp GROUP BY dept ORDER BY 3"),
        "aggregate FILTER": s("SELECT count(*) FILTER (WHERE salary > 260), sum(salary) FILTER (WHERE dept = 'hr') FROM emp"),
        "group_concat ordered": s("SELECT group_concat(name, ',' ORDER BY name DESC) FROM emp"),
        "total": s("SELECT total(salary), total(salary + 0.5) FROM emp"),
        "RIGHT JOIN": s("SELECT e.name, d.title FROM emp e RIGHT JOIN dept d ON d.code = e.dept ORDER BY d.title, e.name"),
        "FULL JOIN": s("SELECT e.name, d.title FROM emp e FULL OUTER JOIN dept d ON d.code = e.dept ORDER BY 1, 2"),
        "JOIN USING": s("SELECT name, title FROM emp JOIN (SELECT code AS dept, title FROM dept) USING (dept) ORDER BY name"),
        "NATURAL JOIN": s("SELECT name, title FROM emp NATURAL JOIN (SELECT code AS dept, title FROM dept) ORDER BY name"),
        "LEFT JOIN USING and *": s("SELECT * FROM (SELECT id, dept FROM emp) LEFT JOIN (SELECT code AS dept, title FROM dept) USING (dept) ORDER BY id"),
        "IS NOT a value": s("SELECT id FROM emp WHERE dept IS NOT 'hr' ORDER BY id"),
        "IS of values": s("SELECT 1 IS 1, NULL IS NULL, 1 IS NULL, 'a' IS NOT 'b'"),
        "IS DISTINCT FROM": s("SELECT NULL IS DISTINCT FROM 1, 1 IS NOT DISTINCT FROM 1"),
        "row values": s("SELECT name FROM emp WHERE (dept, salary) = ('it', 500) ORDER BY id"),
        "row values compared": s("SELECT id FROM emp WHERE (salary, id) < (500, 4) ORDER BY id"),
        "row values IN": s("SELECT id FROM emp WHERE (dept, salary) IN (SELECT dept, max(salary) FROM emp GROUP BY dept) ORDER BY id"),
        "LIMIT of an expression": s("SELECT id FROM emp ORDER BY id LIMIT 1 + 1 OFFSET 2 - 1"),
        "LIMIT -1": s("SELECT id FROM emp ORDER BY id LIMIT -1 OFFSET 3"),
        "LIMIT a, b": s("SELECT id FROM emp ORDER BY id LIMIT 1, 2"),
        "bare column beside max": s("SELECT name, max(salary) FROM emp WHERE id < 4"),
        "EXISTS as a value": s("SELECT EXISTS (SELECT 1 FROM emp WHERE salary > 400)"),
        "correlated subquery": s("SELECT d.code, (SELECT count(*) FROM emp e WHERE e.dept = d.code) FROM dept d ORDER BY 1"),
        "ORDER BY CASE": s("SELECT name FROM emp ORDER BY CASE dept WHEN 'it' THEN 0 ELSE 1 END, name"),
        "ORDER BY COLLATE NOCASE": s("CREATE TABLE w (t TEXT)", "INSERT INTO w VALUES ('b'),('A'),('C')", "SELECT t FROM w ORDER BY t COLLATE NOCASE"),
        "UNION ALL ordered by name": s("SELECT name AS n FROM emp UNION ALL SELECT title FROM dept ORDER BY n LIMIT 3"),
        "VALUES in FROM": s("SELECT column1, column2 FROM (VALUES (1, 'x'), (2, 'y')) ORDER BY 1"),
        "VALUES in WITH": s("WITH v(a, b) AS (VALUES (1, 'x'), (2, 'y')) SELECT b FROM v ORDER BY a"),
        "quoted names": s('CREATE TABLE "Order" ("Select" INTEGER, [from] TEXT, `to` TEXT)', "INSERT INTO \"Order\" VALUES (1, 'a', 'b')", 'SELECT "Select", [from], `to` FROM "Order"', base=[]),
        "main.table": s("SELECT count(*) FROM main.emp"),
        "INDEXED BY": s("CREATE INDEX e_d ON emp (dept)", "SELECT count(*) FROM emp INDEXED BY e_d WHERE dept = 'hr'"),
        "Chinese names": s("CREATE TABLE 員工 (編號 INTEGER PRIMARY KEY, 姓名 TEXT)", "INSERT INTO 員工 VALUES (1, '小陳')", "SELECT 姓名 FROM 員工 WHERE 編號 = 1", base=[]),
    },
    "expressions": {
        "an integer as a condition": s("SELECT id FROM emp WHERE salary > 260 AND 1 ORDER BY id"),
        "WHERE 1=1": s("SELECT count(*) FROM emp WHERE 1=1"),
        "TRUE + 1": s("SELECT TRUE + 1, (2 > 1) + (3 > 1)"),
        "sum of a condition": s("SELECT sum(salary > 260) FROM emp"),
        "|| with a number": s("SELECT 'n' || 5 || 1.5"),
        "division by zero": s("SELECT 1 / 0, 1 % 0"),
        "text plus number": s("SELECT '5' + 1"),
        "bit operators": s("SELECT 6 & 3, 6 | 3, ~5, 1 << 4, 256 >> 2"),
        "== and <>": s("SELECT count(*) FROM emp WHERE dept == 'hr'"),
        "NOTNULL": s("SELECT count(*) FROM emp WHERE dept NOTNULL"),
        "ISNULL": s("SELECT count(*) FROM emp WHERE dept ISNULL"),
        "LIKE ESCAPE": s("SELECT '50%' LIKE '50!%' ESCAPE '!', '505' LIKE '50!%' ESCAPE '!'"),
        "LIKE and case": s("SELECT 'ABC' LIKE 'abc'"),
        "GLOB": s("SELECT name FROM emp WHERE name GLOB '[a-c]*' ORDER BY name"),
        "0xFF": s("SELECT 0xFF"),
        "x'..' literal": s("SELECT x'414243', hex(x'00ff')"),
        "json -> and ->>": s("""SELECT '{"a":{"b":[1,2]}}' -> '$.a.b', '{"a":{"b":"x"}}' ->> '$.a.b'"""),
        "CAST of digits": s("SELECT CAST('12' AS INTEGER), CAST(3.9 AS INTEGER), CAST(12 AS TEXT), CAST('1.5' AS REAL)"),
        "CAST of other text": s("SELECT CAST('12abc' AS INTEGER)"),
        "CAST AS NUMERIC": s("SELECT CAST('12' AS NUMERIC), CAST('1.5' AS NUMERIC)"),
        "iif": s("SELECT iif(1 < 2, 'yes', 'no')"),
        "BETWEEN dates": s("SELECT name FROM emp WHERE hired BETWEEN '2021-01-01' AND '2022-12-31' ORDER BY name"),
        "COLLATE in a condition": s("SELECT id FROM emp WHERE name = 'AMY' COLLATE NOCASE"),
        ":name parameters": s(("SELECT name FROM emp WHERE id = :id AND dept = :d", {"id": 1, "d": "hr"})),
        "@name and $name parameters": s(("SELECT name FROM emp WHERE id = @id AND dept = $d", {"id": 1, "d": "hr"})),
        "?2 parameters": s(("SELECT ?2, ?1", (1, 2))),
    },
    "functions": {
        "date": s("SELECT date('2024-01-31', '+1 month'), date('2024-03-15', 'start of month', '-1 day')"),
        "datetime, time": s("SELECT datetime('2024-02-29 12:30:00', '+1 year', '-30 minutes'), time('10:00', '+90 minutes')"),
        "strftime": s("SELECT strftime('%Y/%m', hired), strftime('%w', hired), strftime('%j', hired) FROM emp ORDER BY id"),
        "julianday": s("SELECT round(julianday('2024-03-01') - julianday('2024-02-01'), 3)"),
        "unixepoch": s("SELECT unixepoch('2024-01-01'), datetime(1704067200, 'unixepoch')"),
        "the current time": s("SELECT length(date('now')), length(datetime('now')), length(CURRENT_TIMESTAMP), length(CURRENT_DATE)"),
        "printf": s("SELECT printf('%05d|%.2f|%s|%-4s|', 42, 3.14159, 'x', 'ab')"),
        "hex, quote, char, unicode": s("SELECT hex('abc'), quote('it''s'), char(65, 66), unicode('A')"),
        "random": s("SELECT typeof(random()), length(randomblob(4))"),
        "mathematics": s("SELECT round(sqrt(2), 4), round(power(2, 10), 1), round(ln(10), 4), round(log10(1000), 4), round(exp(1), 4), round(sin(1), 4), mod(7, 3), round(pi(), 5)"),
        "trunc, ceil, floor": s("SELECT trunc(2.7), ceil(2.1), floor(-2.1)"),
        "changes": s("UPDATE emp SET salary = 1 WHERE id < 3", "SELECT changes()"),
        "last_insert_rowid": s("INSERT INTO emp (name) VALUES ('zed')", "SELECT last_insert_rowid()"),
        "json_extract, json_array, json_object": s("""SELECT json_extract('{"a":[1,2,{"b":3}]}', '$.a[2].b'), json_array(1, 'x', NULL), json_object('k', 1), json_array_length('[1,2,3]')"""),
        "json_each": s("SELECT value FROM json_each('[3,1,2]') ORDER BY value"),
        "json_each of a column": s("CREATE TABLE j (id INTEGER, tags TEXT)", """INSERT INTO j VALUES (1, '["a","b"]'), (2, '["b"]')""", "SELECT j.id FROM j, json_each(j.tags) e WHERE e.value = 'b' ORDER BY j.id", base=[]),
        "json_set, json_remove": s("""SELECT json_set('{"a":1}', '$.b', 2), json_remove('{"a":1,"b":2}', '$.a'), json_type('{"a":1}', '$.a'), json_valid('{x')"""),
        "json_group_array": s("SELECT json_group_array(name) FROM (SELECT name FROM emp WHERE dept = 'hr' ORDER BY id)"),
        "json_group_object": s("SELECT json_group_object(name, salary) FROM (SELECT * FROM emp WHERE dept = 'hr' ORDER BY id)"),
        "text functions": s("SELECT upper('ab'), lower('AB'), trim('  x '), replace('aXa', 'X', '-'), substr('abcdef', -3, 2), instr('hello', 'l')"),
        "substring, concat_ws": s("SELECT substring('abcdef', 2, 3), concat_ws('-', 'a', NULL, 'b')"),
        "zeroblob": s("SELECT length(zeroblob(5))"),
    },
    "schema": {
        "CHECK of a column": s("CREATE TABLE c (n INTEGER CHECK (n > 0))", "INSERT INTO c VALUES (1)", "!INSERT INTO c VALUES (-1)", "SELECT n FROM c", base=[]),
        "CHECK of a table": s("CREATE TABLE c (a INTEGER, b INTEGER, CONSTRAINT ab CHECK (a < b))", "!INSERT INTO c VALUES (2, 1)", "INSERT INTO c VALUES (1, 2)", "!UPDATE c SET a = 5", "SELECT a, b FROM c", base=[]),
        "foreign key": s("CREATE TABLE k (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p(id))", "INSERT INTO p VALUES (1)", "INSERT INTO k VALUES (1, 1), (2, NULL)", "!INSERT INTO k VALUES (3, 9)", "!DELETE FROM p WHERE id = 1", "SELECT count(*) FROM k", base=KEYS),
        "foreign key CASCADE": s("CREATE TABLE k (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES (1), (2)", "INSERT INTO k VALUES (1, 1), (2, 2)", "DELETE FROM p WHERE id = 1", "SELECT id FROM k", base=KEYS),
        "foreign key SET NULL": s("CREATE TABLE k (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p ON DELETE SET NULL ON UPDATE CASCADE)", "INSERT INTO p VALUES (1), (2)", "INSERT INTO k VALUES (1, 1), (2, 2)", "DELETE FROM p WHERE id = 1", "UPDATE p SET id = 7 WHERE id = 2", "SELECT id, p FROM k ORDER BY id", base=KEYS),
        "foreign key DEFERRED": s("CREATE TABLE k (p INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)", "BEGIN", "INSERT INTO k VALUES (1)", "INSERT INTO p VALUES (1)", "COMMIT", "SELECT count(*) FROM k", base=KEYS),
        "AUTOINCREMENT": s("CREATE TABLE a (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT)", "INSERT INTO a (t) VALUES ('x'), ('y')", "DELETE FROM a WHERE id = 2", "INSERT INTO a (t) VALUES ('z')", "SELECT id, t FROM a ORDER BY id", base=[]),
        "DEFAULT of an expression": s("CREATE TABLE d (id INTEGER PRIMARY KEY, at TEXT DEFAULT CURRENT_TIMESTAMP, n INTEGER DEFAULT (1 + 2))", "INSERT INTO d (id) VALUES (1)", "SELECT length(at), n FROM d", base=[]),
        "generated column STORED": s("CREATE TABLE g (w INTEGER, h INTEGER, area INTEGER GENERATED ALWAYS AS (w * h) STORED)", "INSERT INTO g (w, h) VALUES (2, 3)", "UPDATE g SET w = 5", "SELECT area FROM g", base=[]),
        "generated column VIRTUAL": s("CREATE TABLE g (j TEXT, k AS (json_extract(j, '$.k')))", """INSERT INTO g (j) VALUES ('{"k": 5}')""", "SELECT k FROM g", base=[]),
        "COLLATE NOCASE column": s("CREATE TABLE u (name TEXT COLLATE NOCASE UNIQUE)", "INSERT INTO u VALUES ('Amy')", "!INSERT INTO u VALUES ('AMY')", "SELECT count(*) FROM u WHERE name = 'amy'", base=[]),
        "WITHOUT ROWID": s("CREATE TABLE r (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID", "INSERT INTO r VALUES ('a', 'b')", "SELECT v FROM r", base=[]),
        "STRICT": s("CREATE TABLE r (k TEXT, n INTEGER) STRICT", "INSERT INTO r VALUES ('a', 1)", "SELECT n FROM r", base=[]),
        "column without a type": s("CREATE TABLE r (a, b)", "INSERT INTO r VALUES (1, 'x'), ('y', 2.5)", "SELECT a, b FROM r", base=[]),
        "DATETIME, DECIMAL, TINYINT": s("CREATE TABLE r (at DATETIME, d DATE, p DECIMAL(10, 2), n NUMERIC, c NVARCHAR(20), t TINYINT)", "INSERT INTO r VALUES ('2024-01-01 10:00:00', '2024-01-01', 12.5, 3, 'x', 1)", "SELECT at, d, p, n, c, t FROM r", base=[]),
        "CREATE TABLE AS": s("CREATE TABLE top AS SELECT name, salary FROM emp WHERE salary > 260", "SELECT name FROM top ORDER BY name"),
        "temporary table": s("CREATE TEMP TABLE x (n INTEGER)", "INSERT INTO x VALUES (1)", "SELECT n FROM x"),
        "RENAME TO": s("ALTER TABLE emp RENAME TO staff", "SELECT count(*) FROM staff"),
        "RENAME COLUMN": s("ALTER TABLE emp RENAME COLUMN salary TO pay", "SELECT pay FROM emp WHERE id = 1"),
        "DROP COLUMN": s("ALTER TABLE emp DROP COLUMN hired", "SELECT * FROM emp WHERE id = 1"),
        "index on an expression": s("CREATE INDEX e_l ON emp (lower(name))", "SELECT id FROM emp WHERE lower(name) = 'bob'"),
        "partial index": s("CREATE UNIQUE INDEX one_null ON emp (dept) WHERE salary IS NULL", "INSERT INTO emp (id, name, dept, salary) VALUES (7, 'x', 'hr', 1)", "SELECT count(*) FROM emp"),
        "index DESC": s("CREATE INDEX e_s ON emp (salary DESC)", "SELECT id FROM emp WHERE salary > 1 ORDER BY salary DESC, id DESC LIMIT 2"),
        "trigger AFTER INSERT": s("CREATE TABLE log (t TEXT)", "CREATE TRIGGER tr AFTER INSERT ON emp BEGIN INSERT INTO log VALUES ('new ' || NEW.name); END", "INSERT INTO emp (name) VALUES ('zed')", "SELECT t FROM log"),
        "trigger UPDATE OF, WHEN": s("CREATE TRIGGER tr AFTER UPDATE OF salary ON emp FOR EACH ROW WHEN OLD.salary <> NEW.salary BEGIN UPDATE emp SET hired = 'touched' WHERE id = NEW.id; END", "UPDATE emp SET salary = 301 WHERE id = 1", "SELECT hired FROM emp WHERE id = 1"),
        "trigger RAISE": s("CREATE TRIGGER tr BEFORE DELETE ON emp BEGIN SELECT RAISE(ABORT, 'keep them'); END", "!DELETE FROM emp WHERE id = 1", "SELECT count(*) FROM emp"),
        "sqlite_master": s("CREATE INDEX e_d ON emp (dept)", "SELECT type, name, tbl_name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name"),
        "PRAGMA table_info": s("PRAGMA table_info(emp)"),
        "pragma_table_info()": s("SELECT name FROM pragma_table_info('emp') ORDER BY cid"),
        "PRAGMA user_version": s("PRAGMA user_version = 3", "PRAGMA user_version"),
        "PRAGMA journal_mode": s("PRAGMA journal_mode = WAL", "PRAGMA synchronous = NORMAL", "SELECT 1"),
        "UNIQUE ON CONFLICT": s("CREATE TABLE r (k TEXT UNIQUE ON CONFLICT REPLACE, v INTEGER)", "INSERT INTO r VALUES ('a', 1)", "INSERT INTO r VALUES ('a', 2)", "SELECT v FROM r", base=[]),
    },
    "writing": {
        "SAVEPOINT": s("BEGIN", "INSERT INTO dept VALUES ('a', 'A')", "SAVEPOINT s1", "INSERT INTO dept VALUES ('b', 'B')", "ROLLBACK TO s1", "INSERT INTO dept VALUES ('c', 'C')", "RELEASE s1", "COMMIT", "SELECT code FROM dept ORDER BY 1"),
        "SAVEPOINT without BEGIN": s("SAVEPOINT a", "DELETE FROM dept", "ROLLBACK TO a", "RELEASE a", "SELECT count(*) FROM dept"),
        "BEGIN IMMEDIATE": s("BEGIN IMMEDIATE", "DELETE FROM dept", "ROLLBACK", "SELECT count(*) FROM dept"),
        "BEGIN EXCLUSIVE, END": s("BEGIN EXCLUSIVE TRANSACTION", "END TRANSACTION", "SELECT 1"),
        "UPDATE FROM": s("UPDATE emp SET name = emp.name || '@' || d.title FROM dept d WHERE d.code = emp.dept", "SELECT name FROM emp ORDER BY id"),
        "UPDATE of row values": s("UPDATE emp SET (name, salary) = ('x', 1) WHERE id = 1", "SELECT name, salary FROM emp WHERE id = 1"),
        "UPDATE by a subquery": s("UPDATE emp SET salary = 0 WHERE id IN (SELECT id FROM emp ORDER BY id LIMIT 2)", "SELECT sum(salary) FROM emp"),
        "upsert": s("INSERT INTO dept VALUES ('hr', 'New') ON CONFLICT (code) DO UPDATE SET title = excluded.title", "SELECT title FROM dept WHERE code = 'hr'"),
        "upsert, own column bare": s("INSERT INTO dept VALUES ('hr', 'New') ON CONFLICT (code) DO UPDATE SET title = title || '!'", "SELECT title FROM dept WHERE code = 'hr'"),
        "REPLACE INTO": s("REPLACE INTO dept VALUES ('hr', 'New')", "SELECT title FROM dept WHERE code = 'hr'"),
        "INSERT OR IGNORE": s("INSERT OR IGNORE INTO dept VALUES ('hr', 'New'), ('x', 'X')", "SELECT count(*) FROM dept"),
        "UPDATE OR IGNORE": s("UPDATE OR IGNORE dept SET code = 'it' WHERE code = 'hr'", "SELECT code FROM dept ORDER BY 1"),
        "RETURNING": s("INSERT INTO emp (name) VALUES ('zed') RETURNING id, name"),
        "RETURNING *": s("DELETE FROM dept WHERE code = 'fin' RETURNING *"),
        "text into INTEGER": s("INSERT INTO emp (id, name, salary) VALUES (9, 'x', '12')", "SELECT salary + 1 FROM emp WHERE id = 9"),
        "number into TEXT": s("INSERT INTO emp (id, name) VALUES (9, 12)", "SELECT name || '!' FROM emp WHERE id = 9"),
        "ATTACH": s("ATTACH ':memory:' AS other", "CREATE TABLE other.t (n INTEGER)", "INSERT INTO other.t VALUES (1)", "SELECT n FROM other.t", meant="a statement reads and writes one file; to move data, open both and copy (the command line's .import, or two connections)"),
        "ANALYZE, REINDEX": s("ANALYZE", "REINDEX", "SELECT 1"),
        "EXPLAIN QUERY PLAN": s("EXPLAIN QUERY PLAN SELECT * FROM emp WHERE id = 1", any_rows=True),
    },
}


# ---- the Python interface: what a program written for `sqlite3` calls ----


def api_memory(m, path):
    db = m.connect(":memory:")
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    out = [tuple(r) for r in db.execute("SELECT n FROM t")]
    db.close()
    return out


def api_cursor(m, path):
    db = m.connect(path)
    c = db.cursor()
    c.execute("CREATE TABLE t (n INTEGER, s TEXT)")
    c.executemany("INSERT INTO t VALUES (?, ?)", [(i, str(i)) for i in range(5)])
    db.commit()
    c.execute("SELECT n, s FROM t ORDER BY n")
    out = [c.fetchone(), c.fetchmany(2), c.fetchall(), c.fetchone(), [d[0] for d in c.description]]
    db.close()
    return out


def api_execute_gives_a_cursor(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    r = db.execute("INSERT INTO t VALUES (1), (2)")
    out = [r.rowcount, r.lastrowid, db.execute("SELECT count(*) FROM t").fetchone(), db.execute("SELECT n FROM t ORDER BY n").fetchall()]
    db.commit()
    db.close()
    return out


def api_row_factory(m, path):
    db = m.connect(path)
    db.row_factory = m.Row
    r = db.execute("SELECT 1 AS a, 'x' AS b").fetchone()
    out = [r["a"], r["B"], r[1], list(r.keys()), dict(r), tuple(r), len(r)]
    db.close()
    return out


def api_with_connection(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.commit()
    with db:
        db.execute("INSERT INTO t VALUES (1)")
    try:
        with db:
            db.execute("INSERT INTO t VALUES (2)")
            raise ValueError
    except ValueError:
        pass
    out = db.execute("SELECT n FROM t").fetchall()
    db.close()
    return out


def api_commit_and_rollback(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.commit()
    db.execute("INSERT INTO t VALUES (1)")
    db.rollback()
    out = [db.execute("SELECT count(*) FROM t").fetchone()]
    db.execute("INSERT INTO t VALUES (2)")
    db.close()  # never committed
    db = m.connect(path)
    out.append(db.execute("SELECT count(*) FROM t").fetchone())
    db.close()
    return out


def api_exceptions(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY, s TEXT NOT NULL)")
    out = []
    for sql in ("INSERT INTO t VALUES (1, NULL)", "SELECT * FROM missing", "SELEC 1"):
        try:
            db.execute(sql)
        except m.IntegrityError:
            out.append("IntegrityError")
        except m.OperationalError:
            out.append("OperationalError")
    db.close()
    return out


def api_create_function(m, path):
    db = m.connect(path)
    db.create_function("twice", 1, lambda x: x * 2)
    out = db.execute("SELECT twice(21)").fetchone()
    db.close()
    return out


def api_executescript(m, path):
    db = m.connect(path)
    db.executescript("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2);")
    out = db.execute("SELECT count(*) FROM t").fetchone()
    db.close()
    return out


def api_backup(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    other = m.connect(path + ".copy")
    db.backup(other)
    out = other.execute("SELECT n FROM t").fetchall()
    other.close()
    db.close()
    return out


def api_iterdump(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    out = [line for line in db.iterdump() if line.startswith("INSERT")]
    db.close()
    return out


def api_read_only(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.commit()
    db.close()
    db = m.connect("file:" + path.replace("\\", "/") + "?mode=ro", uri=True)
    out = [db.execute("SELECT count(*) FROM t").fetchone()]
    try:
        db.execute("INSERT INTO t VALUES (1)")
        out.append("written")
    except m.OperationalError:
        out.append("refused")
    db.close()
    return out


def api_two_processes(m, path):
    db = m.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    code = f"import importlib; m = importlib.import_module({m.__name__!r}); db = m.connect({path!r}); print(db.execute('SELECT count(*) FROM t').fetchone()[0]); db.execute('INSERT INTO t VALUES (2)'); db.commit(); db.close()"
    p = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    out = [p.stdout.strip(), db.execute("SELECT count(*) FROM t").fetchone()]
    db.close()
    return out


def api_sqlalchemy(m, path):
    import sqlalchemy as sa

    e = sa.create_engine(f"sqlite:///{path}", module=m)
    md = sa.MetaData()
    t = sa.Table("t", md, sa.Column("id", sa.Integer, primary_key=True), sa.Column("s", sa.String(20)))
    md.create_all(e)
    with e.begin() as c:
        c.execute(t.insert(), [{"s": "a"}, {"s": "b"}])
    with e.connect() as c:
        out = [tuple(r) for r in c.execute(sa.select(t).order_by(t.c.id))]
    e.dispose()
    return out


def api_pandas(m, path):
    import pandas as pd

    db = m.connect(path)
    pd.DataFrame({"a": [1, 2], "b": ["x", "y"]}).to_sql("t", db, index=False)
    out = pd.read_sql_query("SELECT * FROM t ORDER BY a", db).values.tolist()
    db.close()
    return out


API = {name[4:].replace("_", " "): f for name, f in list(globals().items()) if name.startswith("api_")}


def plain(v):
    """A value as both can give it: what SQLite has no type for, the way SQLite shows it."""
    if isinstance(v, bool):
        return int(v)
    if isinstance(v, (dict, list)):
        return json.dumps(v, separators=(",", ":"), ensure_ascii=False)
    return v


def rows_of(db, steps):
    out = []
    for step in steps:
        sql, params = step if isinstance(step, tuple) else (step, None)
        if sql.startswith("!"):
            try:
                db.execute(sql[1:])
            except Exception:
                continue
            raise AssertionError(f"was not refused: {sql[1:]}")
        result = db.execute(sql, params) if params is not None else db.execute(sql)
        out = [tuple(plain(v) for v in r) for r in result]
    return out


def compare(want, got, case):
    if case.get("any_rows"):
        return bool(got)
    last = case["steps"][-1]
    if isinstance(last, str) and "ORDER BY" in last.upper():
        return repr(want) == repr(got)
    return sorted(map(repr, want)) == sorted(map(repr, got))


def message(e):
    return f"{type(e).__name__}: {e}".split("\n")[0]


def run_sql(case, path):
    lite = sqlite3.connect(":memory:", isolation_level=None)
    try:
        want = rows_of(lite, case["steps"])
    except Exception as e:
        return "broken", f"SQLite {sqlite3.sqlite_version}: {message(e)}"
    finally:
        lite.close()
    db = qsql.connect(path)
    try:
        got = rows_of(db, case["steps"])
        return ("same", "") if compare(want, got, case) else ("differs", f"SQLite {want!r} | Qsql {got!r}")
    except AssertionError as e:
        return "differs", str(e)
    except Exception as e:
        return "refused", message(e)
    finally:
        db.close()


def run_api(f, tmp, n):
    try:
        want = f(sqlite3, os.path.join(tmp, f"l{n}.db"))
    except ImportError as e:
        return "skipped", str(e)
    try:
        got = f(dbapi2, os.path.join(tmp, f"p{n}.qsql"))
    except Exception as e:
        return "refused", message(e)
    return ("same", "") if repr(got) == repr(want) else ("differs", f"sqlite3 {want!r} | qsql {got!r}")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("groups", nargs="*", help=", ".join([*CASES, "python"]))
    p.add_argument("--failed", action="store_true", help="show only the cases that are neither the same nor meant")
    p.add_argument("--json", help="write every case and how it ended")
    a = p.parse_args()
    results = []
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        for group, cases in CASES.items():
            for name, case in cases.items() if not a.groups or group in a.groups else ():
                kind, note = run_sql(case, os.path.join(tmp, f"c{len(results)}.qsql"))
                if kind not in ("same", "broken") and "meant" in case:
                    kind, note = "meant", case["meant"]
                results.append((group, name, kind, note))
        for name, f in API.items() if not a.groups or "python" in a.groups else ():
            results.append(("python", name, *run_api(f, tmp, len(results))))
    for group, name, kind, note in results:
        if not a.failed or kind not in ("same", "meant"):
            print(f"{group:12} {name:38} {kind:8} {note[:230]}")
    print()
    for g in [*dict.fromkeys(r[0] for r in results), "all"]:
        c = Counter(r[2] for r in results if g in (r[0], "all"))
        print(f"{g:12} {sum(c.values()):4} cases: " + ", ".join(f"{n} {k}" for k, n in c.most_common()))
    if a.json:
        with open(a.json, "w", encoding="utf-8") as out:
            json.dump([dict(zip(("group", "case", "result", "note"), r)) for r in results], out, ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()

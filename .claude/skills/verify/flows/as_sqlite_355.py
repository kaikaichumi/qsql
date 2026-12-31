"""as_sqlite_355.py [EXE DIR]: what SQLite's own versions answer differently, at the surfaces.

Qsql answers as SQLite 3.55 does (ROADMAP.md has the table of what 3.49 and 3.53 say). Each
statement here is one row of that table with the answer of 3.55: it is asked through
`qsql.connect`, through `qsql.dbapi2`, and with EXE (a qsql-server) and DIR (a directory that
does not exist yet) over HTTP. Where the `sqlite3` of the interpreter is 3.55 or later it is
asked too, so that an answer written down wrongly here shows as well. Ends in `BAD: []`.
"""
import json
import os
import socket
import sqlite3
import subprocess
import sys
import time
import urllib.request

import qsql
from qsql import dbapi2

# (an expression, what it is)
VALUES = [
    # a REAL as a text: the digits it is read back from
    ("CAST(0.1 + 0.2 AS TEXT)", "0.30000000000000004"),
    ("CAST(1.0 / 3 AS TEXT)", "0.33333333333333332"),
    ("CAST(1e16 AS TEXT)", "10000000000000000.0"),
    ("CAST(1e17 AS TEXT)", "1.0e+17"),
    ("(0.1 + 0.2) || ''", "0.30000000000000004"),
    ("json_array(1.0 / 3)", "[0.33333333333333332]"),
    ("quote(1.0 / 3)", "0.33333333333333332"),
    ("CAST('0.3333333333333333333333333333' AS REAL) || ''", "0.33333333333333332"),
    ("1.e5 || ''", "100000.0"),
    # a zero has no sign once it is rounded
    ("round(-0.004, 2) || ''", "0.0"),
    ("abs(-0.0) || ''", "0.0"),
    ("printf('%#.2f', -0.004)", "0.00"),
    ("round(0.49999999999999994) || ''", "0.0"),
    # dates
    ("datetime('2024-03-15 24:00:00')", "2024-03-16 00:00:00"),
    ("date('2023-02-30', 'subsec')", "2023-03-02"),
    ("datetime('2024-03-15 10:00', '+24:00')", "2024-03-16 10:00:00"),
    ("date('2023-01-31', '+1 month', 'start of month', 'floor')", "2023-03-01"),
    ("strftime('%Y|%G|%g', '-0447-06-01')", "-0447|-0447|47"),
    ("date('2024-03-15', 'weekday -1')", "2024-03-11"),
    ("date('2024-03-15', 'end of month')", "2024-03-31"),
    ("datetime('2024-03-15', 'end of year')", "2024-12-31 23:59:59"),
    ("datetime('2024-03-15 10:00', 'end of day')", "2024-03-15 23:59:59"),
    # printf
    ("printf('') || '|'", "|"),
    ("printf('%#06x', 255)", "0x00ff"),
    ("printf('%j|%J', 'a\"b', 'a\"b')", 'a\\"b|"a\\"b"'),
    # functions
    ("typeof(substr(x'', 1))", "blob"),
    ("substr('abc', -9223372036854775807)", "abc"),
    ("log(0.5, 4)", -2.0),
    ("log(10, '100x')", None),
    # the word inf
    ("CASE WHEN CAST('inf' AS REAL) > 1e308 AND 'Inf' + 0 > 1e308 THEN 'a number' ELSE 'none' END", "a number"),
    ("CASE WHEN 'inf' = CAST('inf' AS REAL) THEN 'equal' ELSE 'a text' END", "a text"),
    # IN with one value goes by its left side alone
    ("CASE WHEN 'a' IN ('A' COLLATE NOCASE) THEN 'in' ELSE 'out' END", "out"),
    ("CASE WHEN 'a' COLLATE NOCASE IN ('A') THEN 'in' ELSE 'out' END", "in"),
]
# (statements, the rows of the last one)
QUERIES = [
    (["SELECT x.* FROM (SELECT 1 AS id) x RIGHT JOIN (SELECT 2 AS id) y USING (id)"], [[None]]),
    (["SELECT x.*, y.id FROM (SELECT 1 AS id, 5 AS n) x FULL JOIN (SELECT 2 AS id) y USING (id) ORDER BY y.id"], [[1, 5, None], [None, None, 2]]),
    (["SELECT 'a' AS v UNION SELECT 'A' UNION SELECT 'b' COLLATE NOCASE ORDER BY v"], [["A"], ["b"]]),
    (["SELECT typeof(x) FROM (SELECT x FROM (SELECT 1 AS x UNION ALL SELECT 1.0) UNION SELECT 2) ORDER BY 1"], [["integer"], ["integer"]]),
    (["CREATE TABLE up (a INTEGER PRIMARY KEY, b INTEGER, c TEXT)", "INSERT INTO up VALUES (1, 5, 'x')",
      "INSERT INTO up VALUES (1, '7', 'y') ON CONFLICT (a) DO UPDATE SET c = CASE WHEN excluded.b = 7 THEN 'an integer' ELSE 'a text' END",
      "SELECT c FROM up"], [["an integer"]]),
]
BAD = []


def want(name, ok, shown=None):
    if not ok:
        BAD.append((name, shown))
        print("BAD " + name, shown)


def same(a, b):
    return a == b and type(a) is type(b)


def through(name, value, rows):
    """`value(expression)` and `rows(statements)` of one surface, held against the answers."""
    for sql, answer in VALUES:
        got = value(sql)
        want(f"{name}: {sql}", same(got, answer), (got, answer))
    for statements, answer in QUERIES:
        got = rows(statements)
        want(f"{name}: {statements[-1]}", got == answer, (got, answer))
    print(f"{name}: {len(VALUES)} values, {len(QUERIES)} queries")


def by_connection(module):
    def value(sql):
        c = module.connect(":memory:")
        try:
            return c.execute("SELECT " + sql).fetchone()[0]
        finally:
            c.close()

    def rows(statements):
        c = module.connect(":memory:")
        try:
            for s in statements[:-1]:
                c.execute(s)
            return [list(r) for r in c.execute(statements[-1]).fetchall()]
        finally:
            c.close()

    return value, rows


def by_qsql():
    def value(sql):
        with qsql.connect(":memory:") as db:
            return db.execute("SELECT " + sql).fetchall()[0][0]

    def rows(statements):
        with qsql.connect(":memory:") as db:
            for s in statements[:-1]:
                db.execute(s)
            return [list(r) for r in db.execute(statements[-1]).fetchall()]

    return value, rows


def by_server(exe, base):
    os.makedirs(base)
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    log = os.path.join(base, "server.log")
    srv = subprocess.Popen([exe, "--data-dir", os.path.join(base, "data"), "--port", str(port)], stdout=open(log, "w"), stderr=subprocess.STDOUT)
    made = [0]

    def call(path, body):
        req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=json.dumps(body).encode(), method="POST")
        with urllib.request.urlopen(req, timeout=30) as r:
            return json.loads(r.read() or b"null")

    def rows(statements):
        made[0] += 1
        name = f"d{made[0]}"
        call(f"/db/{name}", {"dim": 0})
        for st in statements[:-1]:
            call(f"/db/{name}/sql", {"sql": st})
        return call(f"/db/{name}/sql", {"sql": statements[-1]})["results"][-1]["rows"]

    def value(sql):
        return call("/db/d0/sql", {"sql": "SELECT " + sql})["results"][-1]["rows"][0][0]

    for _ in range(200):
        if "qsql-server listening on" in open(log).read():
            break
        time.sleep(0.05)
    call("/db/d0", {"dim": 0})
    return srv, value, rows


def main():
    print(f"sqlite3 {sqlite3.sqlite_version}, qsql {qsql.__version__}, qsql.dbapi2.sqlite_version {dbapi2.sqlite_version}")
    want("dbapi2.sqlite_version", dbapi2.sqlite_version == "3.55.0" and dbapi2.sqlite_version_info == (3, 55, 0), dbapi2.sqlite_version)
    for text, complete in [("select 1; -- x", False), ("select 1; -- x\n", True), ("select 1; /* x */", True), ("select 1; /* x", False)]:
        want(f"complete_statement({text!r})", dbapi2.complete_statement(text) is complete)
        if sqlite3.sqlite_version_info >= (3, 55):
            want(f"sqlite3.complete_statement({text!r})", sqlite3.complete_statement(text) is complete)
    if sqlite3.sqlite_version_info >= (3, 55):
        through("sqlite3", *by_connection(sqlite3))
    else:
        print("sqlite3 is older than 3.55 and is not asked")
    through("qsql.connect", *by_qsql())
    through("qsql.dbapi2", *by_connection(dbapi2))
    if len(sys.argv) > 2:
        srv, value, rows = by_server(sys.argv[1], sys.argv[2])
        try:
            through("qsql-server", value, rows)
        finally:
            srv.kill()
            srv.wait()
    else:
        print("no server named: the HTTP surface was not asked")
    print("BAD:", BAD)


if __name__ == "__main__":
    main()

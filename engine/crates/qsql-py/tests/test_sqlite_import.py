"""Bringing a SQLite database over (qsql.sqlite_import): SQLite files with awkward contents are
imported, and what came over is read back from the new file and compared with what SQLite
holds; what could not come over must be in the report.

    pytest engine/crates/qsql-py/tests/test_sqlite_import.py
"""

import hashlib
import math
import os
import sqlite3
import struct
import subprocess
import sys
import textwrap
import time

import pytest

import qsql
from qsql import sqlite_import
from qsql.sqlite_import import ImportFailed, import_sqlite, pages


def make(path, script, *inserts):
    """A SQLite file from a script and (sql, rows) pairs."""
    con = sqlite3.connect(path)
    con.executescript(script)
    for sql, rows in inserts:
        con.executemany(sql, rows)
    con.commit()
    con.close()
    return str(path)


def imported(tmp_path, script, *inserts, **options):
    src = make(tmp_path / "old.sqlite", script, *inserts)
    target = str(tmp_path / "new.qsql")
    report = import_sqlite(src, target, **options)
    return report, target


def rows(target, sql, params=None):
    with qsql.connect(target) as db:
        return db.execute(sql, params).rows


def where(items, text):
    """The items of a report section that are about `text`."""
    return [x for x in items if text in x.where]


def same(a, b):
    """Equal and of the same types, value by value (repr tells 1 from 1.0 and True)."""
    return repr(a) == repr(b)


@pytest.fixture(params=["this engine", "an engine without extras"])
def caps(request, monkeypatch):
    """What the importer finds the engine to accept: this engine's answers, and those of an
    engine that has none of SQLite's extras (no views, triggers, CHECK, foreign keys, untyped
    columns ...), so that what is carried over and what is reported are both tested."""
    real = sqlite_import.capabilities()
    if request.param == "this engine":
        return real
    plain = {k: False for k in real}
    monkeypatch.setattr(sqlite_import, "capabilities", lambda refresh=False: dict(plain))
    return plain


# ---- values ----


def test_values_of_every_kind_come_back_exactly(tmp_path):
    values = [
        (1, 2**63 - 1, -(2**63), 2**53 + 1, -0.0, math.inf, -math.inf, 5e-324, 0.1 + 0.2, "", "a\x00b", "繁體中文 ✓ é", b"", b"\x00\xff" * 3),
        (2, 0, -1, None, 1e300, None, 1.5, None, None, None, None, "x" * 1_000_000, None, b"\x01" * 100_000),
    ]
    report, target = imported(
        tmp_path,
        "CREATE TABLE v (id INTEGER PRIMARY KEY, big INTEGER, small INTEGER, odd INTEGER, nz REAL, inf REAL, ninf REAL, tiny REAL, sum REAL, empty TEXT, nul TEXT, text TEXT, eb BLOB, b BLOB)",
        ("INSERT INTO v VALUES (" + ", ".join("?" * 14) + ")", values),
    )
    got = rows(target, "SELECT * FROM v ORDER BY id")
    con = sqlite3.connect(tmp_path / "old.sqlite")
    want = con.execute("SELECT * FROM v ORDER BY id").fetchall()
    con.close()
    # what SQLite gives back is what was put in, but for -0.0, which a REAL column of
    # SQLite keeps as 0.0 (up to 3.53; the SQLite of a later Python kept the sign)
    assert same(want[0][:4] + want[0][5:], values[0][:4] + values[0][5:]) and same(want[1], values[1])
    if same(want[0][4], 0.0):
        assert report.exact, report
    else:
        # a REAL column of Qsql has one zero: the copy says what it changed
        assert [str(x) for x in report.changed] == ["v.nz: 1 negative zero(s) (-0.0) are 0.0 now: a REAL column of Qsql has one zero"], report
        want[0] = want[0][:4] + (0.0,) + want[0][5:]
    assert same(got, want)
    assert report.tables[0].verified and report.tables[0].rows == 2


def test_a_negative_zero_is_kept_or_said_to_be_zero(tmp_path):
    """SQLite keeps the sign of a zero in a column without a type. So does the copy, in a
    column without a type; in a column that is to be REAL it is 0.0, and the report says so."""
    script = "CREATE TABLE z (id INTEGER PRIMARY KEY, plain, mixed, asked, r REAL)"
    data = ("INSERT INTO z VALUES (?, ?, ?, ?, ?)", [(1, -0.0, -0.0, -0.0, 1.5), (2, 1.5, 2, -0.0, -2.5), (3, 0.0, "t", 0.0, 0.0), (4, None, -0.0, 2.5, None)])
    report, target = imported(tmp_path, script, data, column_types={"z.asked": "REAL"})
    con = sqlite3.connect(tmp_path / "old.sqlite")
    want = con.execute("SELECT * FROM z ORDER BY id").fetchall()
    con.close()
    assert same([r[1:4] for r in want], [r[1:4] for r in data[1]])
    got = rows(target, "SELECT * FROM z ORDER BY id")
    # the columns without a type are what they were, the third has one zero
    assert same([r[:3] + r[4:] for r in got], [r[:3] + r[4:] for r in want])
    assert same([r[3] for r in got], [0.0, 0.0, 0.0, 2.5])
    assert [str(x) for x in report.changed] == ["z.asked: 2 negative zero(s) (-0.0) are 0.0 now: a REAL column of Qsql has one zero"]
    assert [str(x) for x in where(report.decisions, "z.plain")] == ["z.plain: no type (ANY): declared without a type, and among its reals 1 negative zero(s) (-0.0), which a REAL column keeps as 0.0"]
    assert report.tables[0].verified and report.tables[0].rows == 4
    with qsql.connect(target) as db:
        assert db.execute("SELECT typeof(plain), typeof(mixed), typeof(asked) FROM z WHERE id = 1").rows == [("real", "real", "real")]
        db.check()


def test_dates_keep_the_form_they_had(tmp_path, caps):
    report, target = imported(
        tmp_path,
        "CREATE TABLE d (id INTEGER PRIMARY KEY, at DATETIME, day DATE, epoch TIMESTAMP, jd DATETIME)",
        ("INSERT INTO d VALUES (?, ?, ?, ?, ?)", [(1, "2024-02-29 12:30:00", "2024-02-29", 1709209800, 2460369.5), (2, "2025-01-01 00:00:00", "2025-01-01", 1735689600, 2460676.5)]),
    )
    assert rows(target, "SELECT at, day, epoch, jd FROM d WHERE id = 1") == [("2024-02-29 12:30:00", "2024-02-29", 1709209800, 2460369.5)]
    types = {c["name"]: c["type"] for c in rows(target, "SELECT tables()")[0][2]}
    # a date in numbers is in a NUMERIC column of SQLite (as DATETIME makes it): so it is in
    # Qsql where the engine has one
    numbers = "NUMERIC" if caps["numeric"] else None
    assert types == {"id": "INTEGER", "at": "TEXT", "day": "TEXT", "epoch": numbers or "INTEGER", "jd": numbers or "REAL"}
    # the declared type is not the one chosen: each column's choice is said
    said = {x.where: x.message for x in report.decisions}
    assert "keep the form they had" in said["d.at"] and "TIMESTAMP" in said["d.epoch"]
    # in text form the dates still compare in time order
    assert rows(target, "SELECT id FROM d WHERE at > '2024-12-31' ORDER BY at") == [(2,)]


def test_a_column_of_several_kinds(tmp_path, caps):
    report, target = imported(
        tmp_path,
        "CREATE TABLE m (id INTEGER PRIMARY KEY, n NUMERIC, a, big NUMERIC, bl)",
        ("INSERT INTO m VALUES (?, ?, ?, ?, ?)", [(1, 3, 1, 2**60 + 1, b"\x00"), (2, 2.5, "x", 0.5, "t"), (3, None, 2.5, 7, None)]),
    )
    types = {c["name"]: c["type"] for c in rows(target, "SELECT tables()")[0][2]}
    got = rows(target, "SELECT n, a, big, bl FROM m ORDER BY id")
    if caps["numeric"] and caps["untyped"]:
        # NUMERIC keeps integers and reals as SQLite does; a column without a type keeps
        # every kind of value: nothing is written differently
        assert types == {"id": "INTEGER", "n": "NUMERIC", "a": "ANY", "big": "NUMERIC", "bl": "ANY"}
        assert same(got, [(3, 1, 2**60 + 1, b"\x00"), (2.5, "x", 0.5, "t"), (None, 2.5, 7, None)])
        assert "no type (ANY)" in where(report.decisions, "m.a")[0].message
        assert report.exact, report
        return
    # integers beside reals: REAL keeps every value of n; big has one a REAL cannot hold
    assert types["n"] == "REAL" and [r[0] for r in got] == [3.0, 2.5, None]
    assert "integers are stored as reals with the same value" in where(report.decisions, "m.n")[0].message
    assert not where(report.changed, "m.n")
    changed = where(report.changed, "m.big")
    assert len(changed) == 1 and "beyond 2^53" in changed[0].message and "rowid 1" in changed[0].message
    # numbers beside text: no one type keeps both
    assert types["a"] == "TEXT" and [r[1] for r in got] == ["1", "x", "2.5"]
    assert "2 number(s) are TEXT now" in where(report.changed, "m.a")[0].message
    assert types["bl"] == "BLOB" and [r[3] for r in got] == [b"\x00", b"t", None]
    assert not report.exact


def test_text_that_is_not_utf8_is_kept_as_its_bytes(tmp_path, caps):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, other TEXT); INSERT INTO t VALUES (1, 'ok', 'a'), (2, CAST(x'61ff62' AS TEXT), 'b'), (3, CAST(x'c3' AS TEXT), 'c'), (4, NULL, 'd')")
    target = str(tmp_path / "new.qsql")
    report = import_sqlite(src, target)
    got = rows(target, "SELECT id, s, other FROM t ORDER BY id")
    if sqlite_import.capabilities()["untyped"]:
        assert got == [(1, "ok", "a"), (2, b"a\xffb", "b"), (3, b"\xc3", "c"), (4, None, "d")]
    else:
        assert got == [(1, b"ok", "a"), (2, b"a\xffb", "b"), (3, b"\xc3", "c"), (4, None, "d")]
    message = " ".join(x.message for x in where(report.changed, "t.s"))
    assert "2 text(s) that are not valid UTF-8" in message and "rowid 2" in message
    assert not where(report.changed, "t.other") and report.tables[0].verified


# ---- names ----


def test_names_that_need_quotes(tmp_path):
    report, target = imported(
        tmp_path,
        """
        CREATE TABLE "select" ("from" INTEGER PRIMARY KEY, "group" TEXT, [order by] TEXT, `a"b` TEXT);
        CREATE INDEX "where" ON "select" ("group", [order by]);
        CREATE TABLE 部門 (編號 INTEGER PRIMARY KEY, 名稱 TEXT NOT NULL UNIQUE);
        CREATE TABLE "Mixed Case" ("Col A" INTEGER, "x y" TEXT);
        CREATE TABLE Users (Name TEXT);
        """,
        ('INSERT INTO "select" VALUES (?, ?, ?, ?)', [(1, "g", "o", "q")]),
        ("INSERT INTO 部門 VALUES (?, ?)", [(10, "研發"), (20, "業務")]),
        ('INSERT INTO "Mixed Case" VALUES (?, ?)', [(1, "z")]),
        ("INSERT INTO Users VALUES (?)", [("amy",)]),
    )
    assert report.exact, report
    tables = {r[0]: r for r in rows(target, "SELECT tables()")}
    assert set(tables) == {"select", "部門", "Mixed Case", "Users"}
    assert [c["name"] for c in tables["select"][2]] == ["from", "group", "order by", 'a"b']
    assert [ix["name"] for ix in tables["select"][4]] == ["where"]
    assert rows(target, 'SELECT "group", "a""b" FROM "select" WHERE "from" = 1') == [("g", "q")]
    assert rows(target, 'SELECT 名稱 FROM 部門 WHERE 編號 = 20') == [("業務",)]
    # names keep their case, and are found without it, as in SQLite
    assert rows(target, "SELECT name FROM users") == [("amy",)]
    assert rows(target, 'SELECT "col a" FROM "mixed case"') == [(1,)]


# ---- keys and row numbers ----


def test_keys_of_every_shape(tmp_path):
    report, target = imported(
        tmp_path,
        """
        CREATE TABLE ip (id INTEGER PRIMARY KEY, v TEXT);
        CREATE TABLE tp (code TEXT PRIMARY KEY, v TEXT);
        CREATE TABLE cp (a TEXT, b INTEGER, v TEXT, PRIMARY KEY (a, b));
        CREATE TABLE wr (k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;
        CREATE TABLE np (k TEXT PRIMARY KEY, v INTEGER);
        """,
        ("INSERT INTO ip VALUES (?, ?)", [(1, "a"), (5, "b"), (1_000_000, "c"), (-7, "d")]),
        ("INSERT INTO tp VALUES (?, ?)", [("hr", "People"), ("it", "Systems")]),
        ("INSERT INTO cp VALUES (?, ?, ?)", [("x", 2, "p"), ("x", 1, "q"), ("y", 1, "r")]),
        ("INSERT INTO wr VALUES (?, ?)", [("b", b"2"), ("a", b"1")]),
        ("INSERT INTO np VALUES (?, ?)", [("a", 1), (None, 2), (None, 3)]),
    )
    tables = {r[0]: r for r in rows(target, "SELECT tables()")}
    # the integer key keeps its gaps and its negative number
    assert rows(target, "SELECT id, v FROM ip ORDER BY id") == [(-7, "d"), (1, "a"), (5, "b"), (1_000_000, "c")]
    assert rows(target, "INSERT INTO ip (v) VALUES ('e') RETURNING id") == [(1_000_001,)]
    assert tables["tp"][3] == ["code"] and tables["cp"][3] == ["a", "b"] and tables["wr"][3] == ["k"]
    assert rows(target, "SELECT a, b FROM cp ORDER BY a, b") == [("x", 1), ("x", 2), ("y", 1)]
    assert rows(target, "SELECT k, v FROM wr ORDER BY k") == [("a", b"1"), ("b", b"2")]
    # NULL in a primary key: SQLite allowed it, so the key is UNIQUE now, and it says so
    assert tables["np"][3] == [] and [ix["unique"] for ix in tables["np"][4]] == [True]
    assert rows(target, "SELECT count(*) FROM np WHERE k IS NULL") == [(2,)]
    assert "2 row(s) have NULL" in where(report.decisions, "table np")[0].message
    if sqlite_import.capabilities()["without_rowid"]:
        assert where(report.carried, "table wr")[0].message == "WITHOUT ROWID"
    else:
        assert where(report.notes, "table wr")[0].message.startswith("WITHOUT ROWID")


def test_row_numbers_with_gaps_are_kept(tmp_path, caps):
    script = "CREATE TABLE g (x TEXT); CREATE TABLE c (x TEXT)"
    inserts = [("INSERT INTO g (rowid, x) VALUES (?, ?)", [(3, "a"), (10, "b"), (11, None)]), ("INSERT INTO c (rowid, x) VALUES (?, ?)", [(1, "a"), (2, "b")])]
    report, target = imported(tmp_path, script, *inserts)
    assert rows(target, "SELECT rowid, x FROM c ORDER BY rowid") == [(1, "a"), (2, "b")]
    assert rows(target, "SELECT rowid, x FROM g ORDER BY rowid") == [(3, "a"), (10, "b"), (11, None)]
    assert rows(target, "INSERT INTO g (x) VALUES ('new') RETURNING rowid") == [(12,)]
    assert not where(report.decisions, "table c")
    columns = [c["name"] for c in {r[0]: r for r in rows(target, "SELECT tables()")}["g"][2]]
    if caps["rowid_insert"]:
        # the engine takes row numbers: they are kept as row numbers
        assert columns == ["x"] and report.exact
        return
    # Qsql numbers such rows itself, from 1: a column keeps the numbers that had gaps
    assert columns == ["rowid", "x"]
    assert '"rowid" INTEGER PRIMARY KEY' in where(report.decisions, "table g")[0].message
    # asked not to: numbered anew, and reported as not carried
    again = tmp_path / "again"
    again.mkdir()
    report, target = imported(again, script, *inserts, keep_rowids=False)
    assert rows(target, "SELECT rowid, x FROM g ORDER BY rowid") == [(1, "a"), (2, "b"), (3, None)]
    assert "numbered 1 to 3" in where(report.not_carried, "table g")[0].message


def test_autoincrement_goes_on_where_sqlite_was(tmp_path, caps):
    report, target = imported(
        tmp_path,
        "CREATE TABLE a (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT NOT NULL, u TEXT UNIQUE NOT NULL); CREATE TABLE b (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT)",
        ("INSERT INTO a (t, u) VALUES (?, ?)", [("x", "1"), ("y", "2"), ("z", "3")]),
        ("DELETE FROM a WHERE id = ?", [(3,), (2,)]),
        ("INSERT INTO b (t) VALUES (?)", [("x",)]),
    )
    assert rows(target, "SELECT id FROM a") == [(1,)]
    # SQLite would give 4 next: numbers of deleted rows are not given again. Without
    # AUTOINCREMENT the engine is made to by a row of number 3 written and deleted, if it
    # numbers above the highest it has given; else the report says what it gives
    got = rows(target, "INSERT INTO a (t, u) VALUES ('w', '9') RETURNING id")
    if not caps["autoincrement"]:
        notes, lost = where(report.notes, "table a"), where(report.not_carried, "table a")
        assert (got == [(4,)] and "next row gets 4" in notes[0].message) or (got == [(2,)] and "the next row gets 2" in lost[0].message and "it gives 2 next" in lost[0].message)
    else:
        assert got == [(4,)]
    assert rows(target, "INSERT INTO b (t) VALUES ('y') RETURNING id") == [(2,)]
    if caps["autoincrement"]:
        assert "AUTOINCREMENT; numbers go on after 3" in where(report.carried, "table a")[0].message


# ---- schema ----


def test_defaults_not_null_and_unique(tmp_path, caps):
    report, target = imported(
        tmp_path,
        """CREATE TABLE d (id INTEGER PRIMARY KEY, a TEXT NOT NULL DEFAULT 'it''s', b INTEGER DEFAULT -1, c REAL DEFAULT 2,
            e TEXT DEFAULT 0, f TEXT DEFAULT CURRENT_TIMESTAMP, g BLOB DEFAULT x'00', h INTEGER DEFAULT NULL, email TEXT UNIQUE,
            p INTEGER, q INTEGER, UNIQUE (p, q))""",
        ("INSERT INTO d (id, email, p, q) VALUES (?, ?, ?, ?)", [(1, "a@x", 1, 1)]),
    )
    with qsql.connect(target) as db:
        db.execute("INSERT INTO d (id) VALUES (2)")
        # SQLite's TEXT column turns DEFAULT 0 into '0': so does the copy's default
        assert db.execute("SELECT a, b, c, e, h FROM d WHERE id = 2").rows == [("it's", -1, 2.0, "0", None)]
        with pytest.raises(qsql.InvalidError):
            db.execute("INSERT INTO d (id, a) VALUES (3, NULL)")
        with pytest.raises(qsql.InvalidError):
            db.execute("INSERT INTO d (id, email) VALUES (4, 'a@x')")
        with pytest.raises(qsql.InvalidError):
            db.execute("INSERT INTO d (id, p, q) VALUES (5, 1, 1)")
        f, g = db.execute("SELECT f, g FROM d WHERE id = 2").first()
    lost = {x.where: x.message for x in report.not_carried}
    if caps["default_expression"]:
        assert len(f) == 19 and "f DEFAULT CURRENT_TIMESTAMP" in where(report.carried, "table d")[0].message
    else:
        assert f is None and "f DEFAULT CURRENT_TIMESTAMP" in lost["table d"]
    if caps["default_blob"]:
        assert g == b"\x00"
    else:
        assert g is None and "BLOB" in lost["d.g"]


def test_constraints_views_triggers_and_generated_columns(tmp_path, caps):
    report, target = imported(
        tmp_path,
        """
        CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE);
        CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id) ON DELETE CASCADE, n INTEGER CHECK (n > 0),
            w INTEGER, h INTEGER, area INTEGER GENERATED ALWAYS AS (w * h) STORED, half AS (w / 2.0), CONSTRAINT two CHECK (n < 100));
        CREATE TABLE orphans (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id));
        CREATE VIEW big AS SELECT * FROM c WHERE n > 10;
        CREATE VIEW bigger AS SELECT count(*) AS k FROM big;
        CREATE TABLE log (m TEXT);
        CREATE TRIGGER c_new AFTER INSERT ON c BEGIN INSERT INTO log VALUES ('new ' || NEW.id); END;
        CREATE TABLE u (k TEXT UNIQUE ON CONFLICT REPLACE, v INTEGER);
        PRAGMA user_version = 3;
        PRAGMA application_id = 77;
        """,
        ("INSERT INTO p VALUES (?, ?)", [(1, "Amy"), (2, "Bob")]),
        ("INSERT INTO c (id, pid, n, w, h) VALUES (?, ?, ?, ?, ?)", [(1, 1, 5, 2, 3), (2, 2, 50, 4, 5)]),
        ("INSERT INTO orphans VALUES (?, ?)", [(1, 1), (2, 9)]),
        ("INSERT INTO u VALUES (?, ?)", [("a", 1)]),
    )
    # the trigger fired in SQLite and is made after the rows: it did not fire again
    assert rows(target, "SELECT m FROM log") == [("new 1",), ("new 2",)]
    assert rows(target, "SELECT id, area, half FROM c ORDER BY id") == [(1, 6, 1.0), (2, 20, 2.0)]
    assert all(t.verified for t in report.tables)
    lost = report.not_carried
    texts = " | ".join(str(x) for x in lost)
    with qsql.connect(target) as db:
        if caps["view"]:
            assert db.execute("SELECT k FROM bigger").rows == [(1,)]
        else:
            views = where(lost, "view ")
            assert [x.where for x in views] == ["view big", "view bigger"] and views[0].sql.startswith("CREATE VIEW big")
        if caps["trigger"]:
            db.execute("INSERT INTO c (id, pid, n, w, h) VALUES (3, 1, 7, 1, 1)")
            assert db.execute("SELECT count(*) FROM log").scalar() == 3
        else:
            assert where(lost, "trigger c_new")[0].sql.startswith("CREATE TRIGGER c_new")
        if caps["check"]:
            with pytest.raises(qsql.Error):
                db.execute("INSERT INTO c (id, n) VALUES (4, -1)")
            with pytest.raises(qsql.Error):
                db.execute("INSERT INTO c (id, n) VALUES (4, 500)")
        else:
            assert "n CHECK (n > 0)" in texts and "CONSTRAINT two CHECK (n < 100)" in texts
        if caps["foreign_key"]:
            with pytest.raises(qsql.Error):
                db.execute("INSERT INTO c (id, pid, n) VALUES (5, 99, 1)")
        else:
            assert "REFERENCES p (id) ON DELETE CASCADE" in texts
        # a row of SQLite that refers to nothing: SQLite did not check, and it is said
        assert "1 row(s) refer to rows that are not there" in where(lost, "table orphans")[0].message
        if caps["generated"]:
            db.execute("UPDATE c SET w = 10 WHERE id = 1")
            assert db.execute("SELECT area, half FROM c WHERE id = 1").first() == (30, 5.0)
        else:
            assert "GENERATED ALWAYS AS (w * h) STORED" in where(lost, "c.area")[0].message
            assert "VIRTUAL" in where(lost, "c.half")[0].message
        if caps["collate"]:
            assert db.execute("SELECT id FROM p WHERE name = 'amy'").rows == [(1,)]
        else:
            assert "COLLATE NOCASE" in where(lost, "table p")[0].message
        if caps["on_conflict"]:
            db.execute("INSERT INTO u VALUES ('a', 2)")
            assert db.execute("SELECT k, v FROM u").rows == [("a", 2)]
        else:
            assert "ON CONFLICT REPLACE" in where(lost, "table u")[0].message
        for pragma, value in (("user_version", 3), ("application_id", 77)):
            if caps[pragma]:
                assert db.execute(f"PRAGMA {pragma}").scalar() == value
            else:
                assert f"it was {value}" in where(lost, f"PRAGMA {pragma}")[0].message
    assert not report.exact


def test_indexes_of_every_kind(tmp_path, caps):
    report, target = imported(
        tmp_path,
        """
        CREATE TABLE t (a INTEGER, b TEXT, c TEXT);
        CREATE INDEX t_ab ON t (a, b);
        CREATE UNIQUE INDEX t_c ON t (c);
        CREATE INDEX t_desc ON t (a DESC);
        CREATE INDEX t_part ON t (b) WHERE a > 0;
        CREATE UNIQUE INDEX t_upart ON t (b) WHERE a > 100;
        CREATE INDEX t_expr ON t (lower(b));
        CREATE INDEX t_nocase ON t (b COLLATE NOCASE);
        """,
        ("INSERT INTO t VALUES (?, ?, ?)", [(1, "x", "p"), (2, "x", "q"), (200, "y", "r")]),
    )
    made = {ix["name"]: ix for ix in rows(target, "SELECT tables()")[0][4]}
    assert made["t_ab"]["columns"] == ["a", "b"] and made["t_c"]["unique"]
    carried = {x.where for x in report.carried}
    lost = {x.where: x.message for x in report.not_carried}
    said = {x.where: x.message for x in report.decisions}
    for name in ("t_desc", "t_part", "t_upart", "t_expr", "t_nocase"):
        where_ = f"index {name}"
        # each is made as written, or made plainer with a decision, or listed as not made
        assert (name in made and where_ in carried) or (name in made and where_ in said) or (name not in made and where_ in lost), name
    if "index t_expr" in lost:
        assert "expression" in lost["index t_expr"]
    if "index t_part" in said:
        assert "every row" in said["index t_part"]
    if "index t_upart" in carried:
        # unique only among the rows its WHERE picks, as in SQLite
        with qsql.connect(target) as db:
            db.execute("INSERT INTO t VALUES (1, 'y', 's')")
            with pytest.raises(qsql.Error):
                db.execute("INSERT INTO t VALUES (300, 'y', 'u')")


def test_keys_longer_than_the_engine_takes(tmp_path):
    long = "長" * 1000  # 3,000 bytes
    report, target = imported(
        tmp_path,
        "CREATE TABLE p (k TEXT PRIMARY KEY, v INTEGER); CREATE TABLE u (k TEXT UNIQUE); CREATE TABLE i (k TEXT); CREATE INDEX i_k ON i (k)",
        ("INSERT INTO p VALUES (?, ?)", [("short", 1), (long, 2)]),
        ("INSERT INTO u VALUES (?)", [("short",), (long,)]),
        ("INSERT INTO i VALUES (?)", [("short",), (long,)]),
    )
    # the rows are all there; the keys are not, and the report says why
    for table in ("p", "u", "i"):
        assert rows(target, f"SELECT count(*) FROM {table}") == [(2,)]
    tables = {r[0]: r for r in rows(target, "SELECT tables()")}
    assert tables["p"][3] == [] and tables["u"][4] == [] and tables["i"][4] == []
    lost = " | ".join(str(x) for x in report.not_carried)
    assert "table p: its primary key (k)" in lost and "table u: UNIQUE (k)" in lost and "index i_k" in lost


def test_full_text_and_spatial_tables(tmp_path):
    report, target = imported(
        tmp_path,
        """
        CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT);
        CREATE VIRTUAL TABLE docs USING fts5(title, body);
        CREATE VIRTUAL TABLE posts_fts USING fts5(title, body, content='posts', content_rowid='id');
        CREATE VIRTUAL TABLE bare USING fts5(t, content='');
        CREATE VIRTUAL TABLE old USING fts4(t);
        CREATE VIRTUAL TABLE boxes USING rtree(id, x0, x1, y0, y1);
        """,
        ("INSERT INTO posts VALUES (?, ?, ?)", [(1, "颱風", "停班停課")]),
        ("INSERT INTO docs (rowid, title, body) VALUES (?, ?, ?)", [(4, "颱風", "停班停課的標準"), (9, "稅", "申報期限")]),
        ("INSERT INTO old VALUES (?)", [("舊的全文",)]),
        ("INSERT INTO boxes VALUES (?, ?, ?, ?, ?)", [(1, 0, 1, 0, 2), (7, -1, 1.5, 3, 4)]),
    )
    tables = {r[0]: r for r in rows(target, "SELECT tables()")}
    # the shadow tables SQLite keeps an index in are not copied
    assert set(tables) == {"posts", "docs", "old", "boxes"}
    assert rows(target, "SELECT rowid, title, body FROM docs ORDER BY rowid") == [(4, "颱風", "停班停課的標準"), (9, "稅", "申報期限")]
    assert rows(target, "SELECT t FROM old") == [("舊的全文",)]
    assert rows(target, "SELECT id, x0, x1, y0, y1 FROM boxes ORDER BY id") == [(1, 0.0, 1.0, 0.0, 2.0), (7, -1.0, 1.5, 3.0, 4.0)]
    assert {t.name: t.source for t in report.tables}["docs"] == "fts5 table"
    lost = {x.where: x.message for x in report.not_carried}
    assert "over table posts" in lost["table posts_fts"] and "no text" in lost["table bare"]
    suggested = {x.where: x.sql for x in report.suggestions}
    assert suggested["table docs"] == 'CREATE RETRIEVAL INDEX "docs_ri" ON "docs" ("title", "body")'
    assert suggested["table posts_fts"] == 'CREATE RETRIEVAL INDEX "posts_fts_ri" ON "posts" ("title", "body")'
    # the suggestion is one that works
    with qsql.connect(target) as db:
        db.execute(suggested["table docs"])
        assert [r[0] for r in db.execute("SELECT rowid FROM retrieve(docs_ri, text => '停班') LIMIT 3")] == [4]
    assert "CREATE RETRIEVAL INDEX" in str(report)


# ---- suggestions and the types asked for ----


def vec(*xs):
    return struct.pack(f"<{len(xs)}f", *xs)


def test_suggestions_are_offered_and_not_done(tmp_path):
    report, target = imported(
        tmp_path,
        "CREATE TABLE s (id INTEGER PRIMARY KEY, meta TEXT, emb BLOB, emb_text TEXT, done BOOLEAN, other BLOB)",
        ("INSERT INTO s VALUES (?, ?, ?, ?, ?, ?)", [(1, '{"a": 1}', vec(0.5, -1, 2, 0.25), "[0.1, 0.2, 0.3]", 1, b"\x00" * 16), (2, '[1, "x"]', vec(1, 1, 1, 1), "[1, 2, 3]", 0, b"\xff" * 16)]),
    )
    types = {c["name"]: c["type"] for c in rows(target, "SELECT tables()")[0][2]}
    assert types == {"id": "INTEGER", "meta": "TEXT", "emb": "BLOB", "emb_text": "TEXT", "done": "INTEGER", "other": "BLOB"}
    said = {x.where: x.message for x in report.suggestions}
    assert '"s.meta": "JSON"' in said["s.meta"]
    assert "VECTOR(4)" in said["s.emb"] and "16 bytes" in said["s.emb"]
    assert "VECTOR(3)" in said["s.emb_text"]
    assert "BOOLEAN" in said["s.done"]
    assert "s.other" not in said  # sixteen bytes that are no numbers are no vector
    assert report.exact


def test_types_asked_for(tmp_path):
    script = "CREATE TABLE s (id INTEGER PRIMARY KEY, meta TEXT, emb BLOB, emb_text TEXT, done BOOLEAN)"
    data = ("INSERT INTO s VALUES (?, ?, ?, ?, ?)", [(1, '{"b": [1, 2.5], "a": "中"}', vec(0.5, -1, 2, 0.1), "[0.1, 0.2, 0.3]", 1), (2, None, None, None, 0)])
    report, target = imported(tmp_path, script, data, column_types={"s.meta": "JSON", "s.emb": "VECTOR(4)", ("s", "emb_text"): "vector(3)", "S.DONE": "BOOLEAN"})
    got = rows(target, "SELECT meta, emb, emb_text, done FROM s ORDER BY id")
    assert got[0][0] == {"b": [1, 2.5], "a": "中"}
    assert got[0][1] == list(struct.unpack("<4f", vec(0.5, -1, 2, 0.1)))
    assert got[0][2] == [struct.unpack("<f", struct.pack("<f", x))[0] for x in (0.1, 0.2, 0.3)]
    assert got[0][3] is True and got[1] == (None, None, None, False)
    assert all("as asked" in x.message for x in report.decisions)
    # the columns are what their types are in Qsql
    assert rows(target, "SELECT vector_dims(emb), json_extract(meta, '$.a') FROM s WHERE done") == [(4, "中")]
    # a value that does not convert stops the import, and leaves nothing behind
    other = tmp_path / "bad"
    other.mkdir()
    with pytest.raises(ImportFailed) as e:
        imported(other, script, data, column_types={"s.emb": "VECTOR(3)"})
    assert "16 bytes, not 12" in str(e.value)
    assert os.listdir(other) == ["old.sqlite"]
    with pytest.raises(ImportFailed, match="not there"):
        import_sqlite(str(other / "old.sqlite"), str(other / "n.qsql"), column_types={"s.nope": "JSON"})
    with pytest.raises(ImportFailed, match="not a type"):
        import_sqlite(str(other / "old.sqlite"), str(other / "n.qsql"), column_types={"s.meta": "DATE"})


# ---- the whole import ----


def test_the_source_is_read_and_never_written(tmp_path):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2)")
    before = hashlib.sha256(open(src, "rb").read()).hexdigest()
    import_sqlite(src, str(tmp_path / "new.qsql"))
    assert hashlib.sha256(open(src, "rb").read()).hexdigest() == before
    assert sorted(os.listdir(tmp_path)) == ["new.qsql", "old.sqlite"]


def test_a_database_with_a_write_ahead_log_is_read_with_what_the_log_holds(tmp_path):
    src = str(tmp_path / "wal.sqlite")
    writer = sqlite3.connect(src)
    writer.execute("PRAGMA journal_mode = WAL")
    writer.execute("PRAGMA wal_autocheckpoint = 0")
    writer.execute("CREATE TABLE t (x INTEGER)")
    writer.executemany("INSERT INTO t VALUES (?)", [(i,) for i in range(100)])
    writer.commit()
    try:
        assert os.path.getsize(src + "-wal") > 0
        report = import_sqlite(src, str(tmp_path / "new.qsql"))
        assert report.tables[0].rows == 100
        assert rows(str(tmp_path / "new.qsql"), "SELECT count(*), sum(x) FROM t") == [(100, 4950)]
    finally:
        writer.close()


def test_an_existing_target_is_kept_unless_asked(tmp_path):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1)")
    target = tmp_path / "new.qsql"
    target.write_bytes(b"mine")
    with pytest.raises(ImportFailed, match="exists"):
        import_sqlite(src, str(target))
    assert target.read_bytes() == b"mine"
    import_sqlite(src, str(target), overwrite=True)
    assert rows(str(target), "SELECT x FROM t") == [(1,)]
    with pytest.raises(ImportFailed, match="not a SQLite database"):
        import_sqlite(str(target), str(tmp_path / "other.qsql"))
    with pytest.raises(ImportFailed, match="no such file"):
        import_sqlite(str(tmp_path / "nothing.sqlite"), str(tmp_path / "other.qsql"))


def test_an_interrupted_import_leaves_no_target(tmp_path):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (x INTEGER, s TEXT)", ("INSERT INTO t VALUES (?, ?)", [(i, "x" * 50) for i in range(20000)]))
    target = tmp_path / "new.qsql"

    def stop(table, phase, done, total):
        if phase == "copy" and done > 0:
            raise KeyboardInterrupt

    original = sqlite_import.TARGET_BATCH_BYTES
    sqlite_import.TARGET_BATCH_BYTES = 64 << 10
    try:
        with pytest.raises(KeyboardInterrupt):
            import_sqlite(src, str(target), progress=stop)
    finally:
        sqlite_import.TARGET_BATCH_BYTES = original
    assert sorted(os.listdir(tmp_path)) == ["old.sqlite"]


def test_a_killed_import_leaves_only_a_partial_file(tmp_path):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (x INTEGER, s TEXT)", ("INSERT INTO t VALUES (?, ?)", [(i, "x" * 50) for i in range(20000)]))
    target = tmp_path / "new.qsql"
    child = textwrap.dedent(
        f"""
        import sys, time
        from qsql import sqlite_import
        sqlite_import.TARGET_BATCH_BYTES = 64 << 10
        def hold(table, phase, done, total):
            if phase == "copy" and done > 0:
                print("copying", flush=True)
                time.sleep(60)
        sqlite_import.import_sqlite({src!r}, {str(target)!r}, progress=hold)
        """
    )
    p = subprocess.Popen([sys.executable, "-c", child], stdout=subprocess.PIPE, text=True)
    try:
        assert p.stdout.readline().strip() == "copying"
    finally:
        p.kill()
        p.wait(30)
    assert not target.exists() and (tmp_path / "new.qsql.partial").exists()
    # the next import starts over
    report = import_sqlite(src, str(target))
    assert report.tables[0].rows == 20000 and sorted(os.listdir(tmp_path)) == ["new.qsql", "old.sqlite"]


def test_a_copy_that_differs_is_caught(tmp_path, monkeypatch):
    src = make(tmp_path / "old.sqlite", "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)", ("INSERT INTO t VALUES (?, ?)", [(i, f"row {i}") for i in range(50)]))
    load = sqlite_import._Importer._load

    def spoil(self, t):
        load(self, t)
        self.db.execute("UPDATE t SET s = 'spoiled' WHERE id = 17")

    monkeypatch.setattr(sqlite_import._Importer, "_load", spoil)
    with pytest.raises(ImportFailed) as e:
        import_sqlite(src, str(tmp_path / "new.qsql"))
    assert "(17, 'row 17')" in str(e.value) and "(17, 'spoiled')" in str(e.value)
    assert sorted(os.listdir(tmp_path)) == ["old.sqlite"]


def test_a_clause_the_engine_says_it_has_but_refuses_is_reported(tmp_path, monkeypatch):
    real = sqlite_import.capabilities()
    if not real["collate_rtrim"]:
        claim, script, said = "collate_rtrim", "CREATE TABLE c (n TEXT COLLATE RTRIM)", "COLLATE"
    elif not real["check"]:
        claim, script, said = "check", "CREATE TABLE c (n TEXT CHECK (n <> ''))", "CHECK"
    else:
        pytest.skip("this engine has all of it")
    monkeypatch.setattr(sqlite_import, "capabilities", lambda refresh=False: {**real, claim: True})
    report, target = imported(tmp_path, script, ("INSERT INTO c VALUES (?)", [("a",), ("b",)]))
    assert rows(target, "SELECT n FROM c ORDER BY n") == [("a",), ("b",)]
    message = where(report.not_carried, "table c")[0].message
    # what was refused, with the engine's own words
    assert message.startswith(said) and "invalid input" in message


def test_many_rows_in_many_batches(tmp_path, monkeypatch):
    monkeypatch.setattr(sqlite_import, "TARGET_BATCH_BYTES", 32 << 10)
    seen = []
    report, target = imported(
        tmp_path,
        "CREATE TABLE big (g TEXT, n INTEGER, s TEXT, PRIMARY KEY (g, n)) WITHOUT ROWID; CREATE TABLE plain (s TEXT)",
        ("INSERT INTO big VALUES (?, ?, ?)", [(f"group {i % 3}", i, f"文字 {i}") for i in range(12000)]),
        ("INSERT INTO plain VALUES (?)", [(f"{i}",) for i in range(5000)]),
        progress=lambda *a: seen.append(a),
    )
    assert report.exact and [t.rows for t in report.tables] == [12000, 5000]
    assert rows(target, "SELECT count(*), sum(n) FROM big") == [(12000, sum(range(12000)))]
    assert {a[1] for a in seen} == {"copy", "verify"} and seen[-1][2] == seen[-1][3]


def test_pages_give_every_row_once(tmp_path):
    with qsql.connect(tmp_path / "p.qsql") as db:
        db.execute("CREATE TABLE k (a TEXT, b INTEGER, v TEXT, PRIMARY KEY (a, b))")
        data = [(a, b, f"{a}{b}") for a in "xyz" for b in range(23)] + [("w", 1, "w1")]
        db.executemany("INSERT INTO k VALUES (?, ?, ?)", data)
        db.execute("CREATE TABLE r (v TEXT)")
        db.executemany("INSERT INTO r VALUES (?)", [(str(i),) for i in range(31)])
        for size in (1, 2, 5, 7, 50, 200):
            got = list(pages(db, "k", ["a", "b", "v"], ["a", "b"], size=size))
            assert got == sorted(data), size
            assert [r[0] for r in pages(db, "r", ["v"], ["rowid"], size=size)] == [str(i) for i in range(31)]

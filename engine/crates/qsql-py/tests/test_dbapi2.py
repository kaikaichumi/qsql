"""`qsql.dbapi2` against the standard library's `sqlite3`: the same code runs on both and must
see the same. `from qsql import dbapi2 as sqlite3` is meant to be all a program changes.

    pytest engine/crates/qsql-py/tests/test_dbapi2.py

A few comparisons need SQL the engine does not have yet (named parameters, the row id an
INSERT gave, constraint violations told apart, functions written in Python, sqlite_master);
a probe finds out, and those tests are skipped with the reason until it is there. What
differs on purpose is tested as the difference it is.

`qsql.dbapi2` behaves as sqlite3 does from Python 3.12 on (`autocommit`, comments before an
INSERT, ...); the comparisons run there, the rest of the tests on every Python.
"""

import ast
import datetime
import gc
import inspect
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import warnings

import pytest

import qsql
from qsql import dbapi2


def _probe(f) -> bool:
    con = dbapi2.connect(":memory:")
    try:
        f(con)
        return True
    except Exception:
        return False
    finally:
        con.close()


def _named(con):
    assert con.execute("SELECT :a", {"a": 1}).fetchone() == (1,)


def _rowid(con):
    con.execute("CREATE TABLE t (n INTEGER)")
    assert con.execute("INSERT INTO t VALUES (5)").lastrowid == 1


def _constraint(con):
    con.execute("CREATE TABLE t (n INTEGER PRIMARY KEY)")
    con.execute("INSERT INTO t VALUES (1)")
    try:
        con.execute("INSERT INTO t VALUES (1)")
    except dbapi2.IntegrityError:
        return
    raise AssertionError("not an IntegrityError")


def _functions(con):
    con.create_function("twice", 1, lambda x: 2 * x)
    assert con.execute("SELECT twice(2)").fetchone() == (4,)


def _master(con):
    con.execute("CREATE TABLE t (n INTEGER)")
    assert con.execute("SELECT name FROM sqlite_master WHERE type = 'table'").fetchall() == [("t",)]


def _case(con):
    assert con.execute("SELECT 1 AS Mixed").description[0][0] == "Mixed"


def _savepoint(con):
    con.execute("CREATE TABLE t (n INTEGER)")
    con.execute("SAVEPOINT a")
    con.execute("RELEASE a")


def needs(probe, what):
    return pytest.mark.skipif(not _probe(probe), reason=f"needs {what} from the SQL side")


NAMED = needs(_named, "named parameters (:a, @a, $a)")
ROWID = needs(_rowid, "the row id an INSERT gave (Rows.last_rowid)")
CONSTRAINT = needs(_constraint, "constraint violations as Error::Constraint")
FUNCTIONS = needs(_functions, "functions written in Python (Database::create_function)")
MASTER = needs(_master, "sqlite_master")
SAVEPOINT = needs(_savepoint, "SAVEPOINT")
CASE = needs(_case, "result columns named in the case they were written (AS Mixed)")


@pytest.fixture
def paths(tmp_path):
    """A path for sqlite3 and one for Qsql."""
    return {sqlite3: str(tmp_path / "lite.db"), dbapi2: str(tmp_path / "q.qsql")}


# sqlite3 as qsql.dbapi2 follows it
COMPARED = sys.version_info >= (3, 12)


def both(f, paths, *args):
    """What `f(module, path)` returns with sqlite3, and with qsql.dbapi2: the same."""
    if not COMPARED:
        pytest.skip("qsql.dbapi2 is compared with sqlite3 as Python 3.12 and later have it")
    want = f(sqlite3, paths[sqlite3], *args)
    got = f(dbapi2, paths[dbapi2], *args)
    assert repr(got) == repr(want), f"sqlite3 {want!r}\nqsql    {got!r}"
    return got


def outcome(f):
    """The value of f(), or the name of the exception it raised."""
    try:
        return f()
    except Exception as e:  # noqa: BLE001
        return type(e).__name__


# ---- what the harness's comparison checks (harness/scripts/sqlite_compat.py, api_*) ----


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


@pytest.mark.parametrize(
    "api",
    [
        api_memory,
        api_cursor,
        pytest.param(api_execute_gives_a_cursor, marks=ROWID),
        api_row_factory,
        api_with_connection,
        api_commit_and_rollback,
        pytest.param(api_exceptions, marks=CONSTRAINT),
        pytest.param(api_create_function, marks=FUNCTIONS),
        api_executescript,
        api_backup,
        pytest.param(api_iterdump, marks=MASTER),
        api_read_only,
    ],
    ids=lambda f: f.__name__[4:],
)
def test_what_the_harness_compares(api, paths):
    both(api, paths)


def test_the_harness_cases_that_need_the_sql_side_run_as_far_as_they_can(paths):
    # what of those cases works before the SQL side has its part: the statements run, and
    # only the row id, the kind of a constraint error and the calls of a function are missing
    def partly(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY, s TEXT NOT NULL)")
        r = db.execute("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
        out = [r.rowcount, db.in_transaction]
        db.commit()
        for sql in ("INSERT INTO t VALUES (1, 'x')", "INSERT INTO t VALUES (3, NULL)", "SELECT * FROM missing", "SELEC 1"):
            try:
                db.execute(sql)
                out.append("ran")
            except m.DatabaseError as e:
                out.append(isinstance(e, (m.IntegrityError, m.OperationalError)))
        db.create_function("twice", 1, lambda x: x * 2)
        db.close()
        return out

    both(partly, paths)


def test_a_second_process_shares_the_file_and_waits_for_its_transaction(tmp_path):
    # as with sqlite3: a second process opens the file at once, reads what the first has
    # committed and writes; while the first holds a write transaction, a write of the second
    # waits `timeout` for it, then gets "database is locked"
    path = str(tmp_path / "q.qsql")
    db = dbapi2.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    code = (
        "import sys; from qsql import dbapi2 as m\n"
        f"db = m.connect({path!r}, timeout=float(sys.argv[1]))\n"
        "print(db.execute('SELECT count(*) FROM t').fetchone()[0])\n"
        "try:\n"
        "    db.execute('INSERT INTO t VALUES (2)'); db.commit()\n"
        "except m.OperationalError as e:\n"
        "    print('refused', 'database is locked' in str(e)); raise SystemExit\n"
        "print('written'); db.close()\n"
    )
    # the first holds a write transaction: an INSERT not committed yet
    db.execute("INSERT INTO t VALUES (10)")
    began = time.monotonic()
    p = subprocess.run([sys.executable, "-c", code, "0.5"], capture_output=True, text=True, timeout=60)
    assert p.stdout.split() == ["1", "refused", "True"], p.stderr
    assert time.monotonic() - began >= 0.5
    # a holder that commits within the timeout lets the second one write
    child = subprocess.Popen([sys.executable, "-c", code, "20"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    time.sleep(1.0)
    db.commit()
    out, err = child.communicate(timeout=60)
    assert out.split() == ["1", "written"], err
    assert db.execute("SELECT count(*) FROM t").fetchone() == (3,)
    db.close()


# ---- the module ----


@pytest.mark.skipif(not COMPARED, reason="sqlite3 as Python 3.12 and later have it")
def test_the_module_has_sqlite3s_names():
    # sqlite3's authorizer and limit constants (SQLITE_*) and its deprecated version, which
    # say things about an SQLite library that is not here, are left out
    absent = {name for name in dir(sqlite3) if name.startswith(("SQLITE_", "_")) or name in ("version", "version_info", "dbapi2", "dump", "datetime", "time", "collections")}
    missing = [name for name in dir(sqlite3) if name not in absent and not hasattr(dbapi2, name)]
    assert missing == []
    # threadsafety is left out: sqlite3's says how its SQLite library was built
    for name in ("SQLITE_OK", "SQLITE_DENY", "SQLITE_IGNORE", "PARSE_DECLTYPES", "PARSE_COLNAMES", "LEGACY_TRANSACTION_CONTROL", "apilevel", "paramstyle"):
        assert getattr(dbapi2, name) == getattr(sqlite3, name), name
    assert dbapi2.sqlite_version_info >= (3, 35, 0)  # RETURNING, which Qsql has
    assert dbapi2.Binary is memoryview and dbapi2.Date is datetime.date and dbapi2.Timestamp is datetime.datetime
    assert dbapi2.DateFromTicks(0) == sqlite3.DateFromTicks(0) and dbapi2.TimestampFromTicks(0) == sqlite3.TimestampFromTicks(0)


def test_the_exceptions_are_pep_249s():
    names = ["Warning", "Error", "InterfaceError", "DatabaseError", "DataError", "OperationalError", "IntegrityError", "InternalError", "ProgrammingError", "NotSupportedError"]
    for a in names:
        for b in names:
            assert issubclass(getattr(dbapi2, a), getattr(dbapi2, b)) == issubclass(getattr(sqlite3, a), getattr(sqlite3, b)), (a, b)
    con = dbapi2.connect(":memory:")
    for name in names:
        assert getattr(con, name) is getattr(dbapi2, name)
    con.close()
    # the exceptions of 0.13.0 are among them, and still the built-in ones they were
    assert dbapi2.Error is qsql.Error
    assert issubclass(qsql.IntegrityError, qsql.InvalidError) and issubclass(qsql.InvalidError, ValueError)
    assert issubclass(qsql.BusyError, dbapi2.OperationalError) and issubclass(qsql.BusyError, ValueError)
    assert issubclass(qsql.TransactionError, dbapi2.OperationalError) and issubclass(qsql.TransactionError, ValueError)
    assert issubclass(qsql.StorageError, dbapi2.OperationalError) and issubclass(qsql.StorageError, RuntimeError)
    assert issubclass(qsql.CorruptError, qsql.StorageError)
    assert not issubclass(qsql.BusyError, qsql.InvalidError) and not issubclass(dbapi2.OperationalError, qsql.InvalidError)


def test_complete_statement():
    # (a comment after the last statement, with no end of line: complete to SQLite up to
    # 3.53, and to qsql.dbapi2; not to the SQLite of a later Python, which the comparison
    # therefore leaves out)
    answers = {"SELECT 1": False, "SELECT 1;": True, "SELECT 'a;": False, "SELECT 'a'';';": True, "select 1 -- x;": False, "select 1; -- x": True, "select 1; -- x\n": True, "/* ; */": False, "select 1; /* x */": True, "CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1;": False, "CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT CASE WHEN 1 THEN 2 END; END;": True, ";": True, "": False}
    for text, complete in answers.items():
        assert dbapi2.complete_statement(text) == complete, text
        if COMPARED and (sqlite3.sqlite_version_info < (3, 54) or text != "select 1; -- x"):
            assert sqlite3.complete_statement(text) == complete, text


def _as_this_sqlite(lite, answer):
    """A date of Qsql's as the SQLite at hand writes it, in the two places where SQLite's own
    versions write a local time differently and Qsql writes what those up to 3.53 do (asked
    of 3.43, 3.49, 3.50 and 3.53; ROADMAP.md). SQLite 3.55 writes a 29th of February in a
    year that has none as the 1st of March (the local time of a far year is that of a year
    near 2000, and 1900 is asked about as 2000), and the year before 1 that strftime's %Y
    writes has four digits there. The SQLite at hand is asked which of the two it does."""
    if not isinstance(answer, str):
        return answer
    day = re.match(r"(-?\d+)-02-29(.*)", answer, re.S)
    if day and (int(day[1]) % 4 != 0 or int(day[1]) % 400 in (100, 200, 300)) and lite.execute("SELECT date('2023-02-29', 'start of day')").fetchone()[0] == "2023-03-01":
        answer = f"{day[1]}-03-01{day[2]}"
    year = re.match(r"-(\d{1,3})-(.*)", answer, re.S)
    if year and lite.execute("SELECT strftime('%Y', 1721058)").fetchone()[0] == "-0001":
        answer = f"-{int(year[1]):04d}-{year[2]}"
    return answer


def test_local_time_is_the_machines():
    """`localtime` and `utc` go by the time zone of the machine, which SQLite reads too: the
    same answers on any machine (the files of statements with SQLite's answers hold none
    that depend on it)."""
    lite, mine = sqlite3.connect(":memory:"), dbapi2.connect(":memory:")

    def same(sql, moment):
        ours = [tuple(_as_this_sqlite(lite, v) for v in row) for row in mine.execute(sql, (moment,) * 5).fetchall()]
        assert ours == lite.execute(sql, (moment,) * 5).fetchall(), (moment, sqlite3.sqlite_version)

    for moment in ["2024-01-15 10:20:30", "2024-07-15 23:59:59", "2024-03-31 01:30:00", "2024-11-03 01:30:00", "1999-12-31 23:00:00", "2024-03-15 24:00"]:
        same("SELECT datetime(?, 'localtime'), datetime(?, 'utc'), datetime(?, 'utc', 'localtime'), strftime('%s', ?, 'utc'), date(?, '+1 month', 'utc')", moment)
    # years the C library is not asked about: SQLite asks about a year near 2000 instead
    for moment in ["0801-01-01", "1900-03-01 00:00:00", "1900-02-28 20:00:00", "1965-04-10 12:00:00", "1969-12-31 23:59:59", "2038-01-18 00:00:01", "2040-07-01 12:00:00", "2100-02-28 23:59:59.999", 5, 2460000.5]:
        same("SELECT datetime(?, 'localtime'), datetime(?, 'utc'), julianday(?, 'utc'), julianday(?, 'localtime'), datetime(?, 'localtime', 'utc')", moment)
    lite.close()
    mine.close()


def test_a_date_as_this_sqlite_writes_it():
    """The two rewritings above change nothing else: a date as an older SQLite writes it stays
    as it is, whichever SQLite is at hand, and so does what both write alike."""

    class Lite:
        """A SQLite that answers the two questions as one before 3.54 does, or as 3.55."""

        def __init__(self, later):
            self.later = later

        def execute(self, sql):
            answers = {"SELECT date('2023-02-29', 'start of day')": ("2023-02-29", "2023-03-01"), "SELECT strftime('%Y', 1721058)": ("-001", "-0001")}
            return type("Rows", (), {"fetchone": lambda rows: (answers[sql][self.later],)})()

    for text in ["1900-02-29 19:00:00", "2100-02-29 22:00:00.000", "-447-11-01 07:52:02.496", "-1-01-01", "2024-02-29 10:00:00", "2000-02-29", "1900-02-28 23:00:00", "-0447-11-01 12:52:02", "-4713-11-24", "0000-02-29", 5, None, 2415080.29]:
        assert _as_this_sqlite(Lite(0), text) == text, text
    later = {"1900-02-29 19:00:00": "1900-03-01 19:00:00", "2100-02-29 22:00:00.000": "2100-03-01 22:00:00.000", "0001-02-29": "0001-03-01", "-447-11-01 07:52:02.496": "-0447-11-01 07:52:02.496", "-1-01-01": "-0001-01-01",
             "2024-02-29 10:00:00": "2024-02-29 10:00:00", "2000-02-29": "2000-02-29", "0000-02-29": "0000-02-29", "1900-02-28 23:00:00": "1900-02-28 23:00:00", "-0447-11-01 12:52:02": "-0447-11-01 12:52:02", "-4713-11-24": "-4713-11-24"}
    for text, wanted in later.items():
        assert _as_this_sqlite(Lite(1), text) == wanted, text


_ZONES = "import re\n\n\n" + inspect.getsource(_as_this_sqlite) + r"""
import random, sqlite3
from qsql import dbapi2

r = random.Random(7)
lite, mine = sqlite3.connect(":memory:"), dbapi2.connect(":memory:")
queries = ["datetime(?, 'localtime')", "datetime(?, 'utc')", "julianday(?, 'utc')", "julianday(?, 'localtime')", "datetime(?, 'utc', 'localtime')", "datetime(?, 'localtime', 'utc')",
           "strftime('%s', ?, 'utc')", "date(?, '+1 month', 'utc')", "datetime(?, 'localtime', '+1 day', 'utc')", "strftime('%Y-%m-%d %H:%M:%f', ?, 'subsec', 'localtime')"]
# the hours summer time leaves out and has twice, the ends of what the C library is asked about,
# and the 29th of February that 1900 and 2100 do not have
moments = ["2024-01-15 10:20:30", "2024-07-15 23:59:59", "2024-03-10 02:30:00", "2024-03-31 01:30:00", "2024-11-03 01:30:00", "2024-10-27 02:30:00", "2024-03-15 24:00",
           "1900-03-01 00:00:00", "1900-02-28 23:30:00", "2100-02-28 23:59:59.999", "2100-03-01 03:00:00", "0801-01-01", "0001-01-02 00:00:00", "1969-12-31 23:59:59",
           "1970-01-01 00:00:00", "2038-01-17 23:59:59", "2038-01-18 00:00:01", "2040-03-11 07:30:00", "1965-04-10 12:00:00", "9998-12-31 20:00:00", 2460000.5, 2440587.5, 2465443.5, 5, 1000.5]
for _ in range(400):
    y = r.choice([r.randint(1, 9998), r.randint(1890, 2110), r.randint(1960, 2045)])
    text = f"{y:04d}-{r.randint(1, 12):02d}-{r.randint(1, 28):02d} {r.randint(0, 23):02d}:{r.randint(0, 59):02d}:{r.randint(0, 59):02d}"
    moments.append(r.choice([text, text + f".{r.randint(0, 999):03d}", round(r.uniform(2, 5373483), r.choice([0, 1, 5]))]))
differ, by_version = [], 0
for m in moments:
    for sql in queries:
        a, b = (c.execute("SELECT " + sql, (m,)).fetchone()[0] for c in (lite, mine))
        if a != b and a == _as_this_sqlite(lite, b):
            by_version += 1
        elif a != b:
            differ.append((sql, m, a, b))
ahead = [lite.execute("SELECT round((julianday(?, 'localtime') - julianday(?)) * 24, 2)", (d, d)).fetchone()[0] for d in ("2024-01-15 12:00:00", "2024-07-15 12:00:00")]
print(repr((ahead, len(moments) * len(queries), differ[:80], len(differ), by_version)))
"""


def test_local_time_in_other_time_zones():
    """The same under time zones with summer time, half hours and the other half of the world
    (`TZ`, which the C library reads on every system: as `EST5EDT` on Windows, by the name of
    the zone elsewhere), for years from 1 to 9998: before 1970 and after 2037 SQLite asks
    about the same day of a year near 2000."""
    windows = os.name == "nt"
    zones = ["EST5EDT", "CET-1CEST", "NST3:30NDT", "UTC0"] if windows else ["America/New_York", "Europe/Berlin", "Australia/Sydney", "Asia/Kathmandu", "UTC"]
    moved = []
    for zone in zones:
        p = subprocess.run([sys.executable, "-c", _ZONES], env={**os.environ, "TZ": zone}, capture_output=True, text=True, timeout=300)
        assert p.returncode == 0, (zone, p.stderr[-2000:])
        ahead, answers, differ, count, by_version = ast.literal_eval(p.stdout.strip().splitlines()[-1])
        # (every one of them on a line of its own: what pytest shows of a long list leaves the middle out)
        for row in differ:
            print(zone, row)
        assert answers > 4000 and count == 0, f"{zone}: {count} of {answers} answers are not those of SQLite {sqlite3.sqlite_version} (statement, moment, SQLite's, Qsql's above)"
        # (what SQLite's versions write differently is a few answers in a thousand, and none before 3.54)
        assert by_version < answers / 100 and (by_version == 0 or sqlite3.sqlite_version_info >= (3, 54)), (zone, by_version, sqlite3.sqlite_version)
        moved.append(ahead)
    # (the zones were in force: a system without their files takes every name for UTC)
    if windows or os.path.exists("/usr/share/zoneinfo/America/New_York"):
        assert moved[0] == [-5.0, -4.0] and moved[1] == [1.0, 2.0], moved


# ---- cursors ----


def test_what_a_cursor_says_after_each_kind_of_statement(paths):
    def run(m, path):
        db = m.connect(path)
        cur = db.cursor()
        out = [("fresh", cur.rowcount, cur.lastrowid, cur.description, cur.arraysize)]
        for sql in ["SELECT 1 AS one", "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)", "INSERT INTO t (id, s) VALUES (1, 'a'), (2, 'b')", "SELECT 2", "UPDATE t SET s = s || '!' WHERE id > 1", "DELETE FROM t WHERE id = 5", "SELECT s FROM t WHERE id = 99", "DROP TABLE t"]:
            cur.execute(sql)
            out.append((sql.split()[0], cur.rowcount, cur.description, cur.fetchall(), db.in_transaction))
        db.close()
        return out

    both(run, paths)


def test_returning_rows_are_rows(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)")
        cur = db.execute("INSERT INTO t (id, s) VALUES (5, 'e') RETURNING id, s")
        out = [cur.description, cur.fetchall(), cur.rowcount]
        cur = db.execute("DELETE FROM t WHERE id = 5 RETURNING s")
        out += [cur.fetchall(), cur.rowcount]
        db.close()
        return out

    both(run, paths)


def test_fetching(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER)")
        db.executemany("INSERT INTO t VALUES (?)", ((i,) for i in range(10)))
        cur = db.execute("SELECT n FROM t ORDER BY n")
        out = [cur.fetchmany(), cur.fetchmany(3)]
        cur.arraysize = 2
        out += [cur.fetchmany(), outcome(lambda: cur.fetchmany(-1)), outcome(lambda: cur.fetchmany(0)), cur.fetchone(), cur.fetchall(), cur.fetchmany()]
        out.append(outcome(lambda: setattr(cur, "arraysize", -1)))
        out.append([row for row in db.execute("SELECT n FROM t WHERE n < 3 ORDER BY n")])
        cur = db.execute("SELECT n FROM t WHERE n < 2 ORDER BY n")
        out += [next(cur), list(cur), iter(cur) is cur, db.cursor().fetchone(), db.cursor().fetchall()]
        db.close()
        return out

    both(run, paths)


def test_one_statement_at_a_time(paths):
    def run(m, path):
        db = m.connect(path)
        out = []
        for sql in ["SELECT 1; SELECT 2", "SELECT 1;", "SELECT 1; -- note", "SELECT 1; /* x */ ", "SELECT ';' AS s", "SELECT 1;;"]:
            out.append(outcome(lambda: db.execute(sql).fetchall()))
        out.append(outcome(lambda: db.executemany("SELECT ?", [(1,), (2,)])))
        out.append(outcome(lambda: db.executemany("WITH c AS (SELECT ? AS n) SELECT n FROM c", [(1,), (2,)])))
        out.append(outcome(lambda: db.execute(b"SELECT 1")))
        out.append(outcome(lambda: db.execute("").fetchall()))
        db.close()
        return out

    both(run, paths)


def test_binding(paths):
    def run(m, path):
        db = m.connect(path)
        out = []
        for params in [(1, 2), (), {"a": 1}, [7], "x", "xy", None, 5]:
            out.append(outcome(lambda: db.execute("SELECT ?", params).fetchall()))
        for value in [[1, 2] if m is sqlite3 else object(), 2**70, True, False, bytearray(b"x"), memoryview(b"y"), 1.5, "繁體", b"\x00\xff", None]:
            out.append(outcome(lambda: db.execute("SELECT ?", (value,)).fetchall()))
        db.close()
        return out

    both(run, paths)


def test_qsql_sql_that_sqlite_has_not_got_goes_through(tmp_path):
    # a cast written `::`, a vector given as a list
    db = dbapi2.connect(":memory:")
    seen = []
    db.set_trace_callback(seen.append)
    db.execute("CREATE TABLE v (id INTEGER PRIMARY KEY, e VECTOR(2))")
    db.execute("INSERT INTO v VALUES (?, ?)", (1, [0.5, 1.5]))
    assert db.execute("SELECT '12'::INTEGER + ?, e FROM v", (1,)).fetchall() == [(13, [0.5, 1.5])]
    assert seen[-1] == "SELECT '12'::INTEGER + 1, e FROM v"
    db.close()


@NAMED
def test_named_parameters(paths):
    def run(m, path):
        db = m.connect(path)
        out = []
        for params in [{"a": 1, "b": "x"}, {"a": 1}, (3, "y")]:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", DeprecationWarning)
                out.append(outcome(lambda: db.execute("SELECT :a, :b, :a", params).fetchall()))
        out.append(outcome(lambda: db.execute("SELECT @x, $y", {"x": 1, "y": 2}).fetchall()))
        db.close()
        return out

    both(run, paths)


def test_closed_cursors_and_connections(paths):
    def run(m, path):
        db = m.connect(path)
        cur = db.execute("SELECT 1")
        cur.close()
        out = [outcome(lambda: cur.execute("SELECT 1")), outcome(cur.fetchone), outcome(cur.fetchall)]
        other = db.cursor()
        db.close()
        db.close()
        out += [outcome(lambda: db.execute("SELECT 1")), outcome(db.cursor), outcome(lambda: other.execute("SELECT 1")), outcome(db.commit), outcome(lambda: db.in_transaction), outcome(lambda: db.total_changes)]
        return out

    both(run, paths)


def test_a_connection_belongs_to_its_thread_unless_told(paths):
    def run(m, path):
        db = m.connect(path)
        free = m.connect(path, check_same_thread=False)
        seen = []

        def other():
            seen.append(outcome(lambda: db.execute("SELECT 1")).__class__.__name__)
            seen.append(outcome(lambda: free.execute("SELECT 1").fetchall()))

        t = threading.Thread(target=other)
        t.start()
        t.join()
        db.close()
        free.close()
        return seen

    got = both(run, paths)
    assert got[0] == "str"


def test_rows(paths):
    def run(m, path):
        db = m.connect(path)
        db.row_factory = m.Row
        a = db.execute("SELECT 1 AS a, 'x' AS b, 2 AS a").fetchone()
        b = db.execute("SELECT 1 AS a, 'x' AS b, 2 AS a").fetchone()
        c = db.execute("SELECT 1 AS z, 'x' AS b, 2 AS a").fetchone()
        out = [a["A"], a["B"], a[2], a[-1], a[0:2], a.keys(), len(a), 1 in a, a == b, a != c, hash(a) == hash(b), outcome(lambda: a["missing"]), outcome(lambda: a[9]), dict(a), list(a)]
        out.append(outcome(lambda: a < b))
        cur = db.cursor()
        cur.row_factory = None
        out.append(cur.execute("SELECT 1 AS a").fetchone())
        db.row_factory = lambda cursor, row: {d[0]: v for d, v in zip(cursor.description, row)}
        out.append(db.execute("SELECT 1 AS a, 2 AS b").fetchone())
        db.close()
        return out

    both(run, paths)
    assert isinstance(dbapi2.connect(":memory:").execute("SELECT 1").fetchone(), tuple)


@CASE
def test_column_names_keep_their_case(paths):
    def run(m, path):
        db = m.connect(path)
        db.row_factory = m.Row
        db.execute("CREATE TABLE People (Id INTEGER PRIMARY KEY, FullName TEXT)")
        db.execute("INSERT INTO People VALUES (1, 'Amy')")
        row = db.execute("SELECT Id, FullName AS Name FROM People").fetchone()
        out = [row.keys(), dict(row), row["name"]]
        db.close()
        return out

    both(run, paths)


def test_text_factory(paths):
    def run(m, path):
        db = m.connect(path)
        out = []
        for factory in [bytes, lambda b: b.decode().upper(), str]:
            db.text_factory = factory
            out.append(db.execute("SELECT 'abc', 1, ?, NULL, '中'", (b"\x00",)).fetchone())
        db.close()
        return out

    both(run, paths)


# ---- transactions ----


def test_implicit_transactions(paths):
    def run(m, path):
        db = m.connect(path)
        other = m.connect(path, timeout=0.2)
        out = [db.isolation_level, db.in_transaction]
        db.execute("CREATE TABLE t (n INTEGER)")
        out.append(db.in_transaction)
        db.execute("INSERT INTO t VALUES (1)")
        out += [db.in_transaction, other.execute("SELECT count(*) FROM t").fetchone(), db.execute("SELECT count(*) FROM t").fetchone()]
        # the other connection's write waits for this transaction, then gives up
        out.append(outcome(lambda: other.execute("INSERT INTO t VALUES (9)")))
        db.commit()
        out += [db.in_transaction, other.execute("SELECT count(*) FROM t").fetchone()]
        db.execute("UPDATE t SET n = 2")
        db.rollback()
        out.append(db.execute("SELECT n FROM t").fetchall())
        db.close()
        other.close()
        return out

    got = both(run, paths)
    assert got[6] == "OperationalError"


@pytest.mark.skipif(sys.version_info < (3, 12), reason="sqlite3 before Python 3.12 does not look past a comment")
def test_the_first_word_decides_as_in_sqlite3(paths):
    # sqlite3 begins a transaction, and counts rows, for a text whose first word (after
    # spaces and comments) is INSERT, UPDATE, DELETE or REPLACE
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER)")
        cur = db.execute("-- a note\n/* and another */ INSERT INTO t VALUES (1)")
        out = [db.in_transaction, cur.rowcount]
        cur = db.execute("  \n\tinsert INTO t VALUES (2)")
        out += [db.in_transaction, cur.rowcount]
        db.close()
        db = m.connect(path)
        out.append(db.execute("SELECT n FROM t ORDER BY n").fetchall())
        db.close()
        return out

    both(run, paths)


def test_isolation_level_and_autocommit(paths):
    def run(m, path):
        db = m.connect(path, isolation_level=None)
        out = [db.isolation_level]
        db.execute("CREATE TABLE t (n INTEGER)")
        db.execute("INSERT INTO t VALUES (1)")
        out.append(db.in_transaction)
        db.execute("BEGIN")
        db.execute("INSERT INTO t VALUES (2)")
        out.append(db.in_transaction)
        db.execute("ROLLBACK")
        out.append(db.execute("SELECT count(*) FROM t").fetchone())
        db.isolation_level = "IMMEDIATE"
        db.execute("INSERT INTO t VALUES (3)")
        out.append(db.in_transaction)
        db.isolation_level = None  # commits
        out += [db.in_transaction, outcome(lambda: setattr(db, "isolation_level", "SOMETIMES")), outcome(lambda: setattr(db, "isolation_level", 1))]
        out.append(outcome(lambda: db.execute("COMMIT")).__class__.__name__)
        db.close()
        db = m.connect(path, autocommit=True)
        db.execute("INSERT INTO t VALUES (4)")
        out += [db.autocommit, db.in_transaction]
        db.close()
        db = m.connect(path, autocommit=False)
        out += [db.autocommit, db.in_transaction]
        db.execute("INSERT INTO t VALUES (5)")
        db.rollback()
        db.execute("INSERT INTO t VALUES (6)")
        db.commit()
        out.append(db.execute("SELECT n FROM t ORDER BY n").fetchall())
        db.close()
        out.append(outcome(lambda: m.connect(path, autocommit="yes")))
        return out

    both(run, paths)


def test_errors_of_transactions(paths):
    def run(m, path):
        db = m.connect(path, isolation_level=None)
        out = [outcome(lambda: db.execute("COMMIT")), outcome(lambda: db.execute("ROLLBACK"))]
        db.execute("BEGIN")
        out.append(outcome(lambda: db.execute("BEGIN")))
        db.execute("ROLLBACK")
        db.close()
        return out

    both(run, paths)


def test_the_with_block(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER)")
        with db as same:
            out = [same is db]
            db.execute("INSERT INTO t VALUES (1)")
        out.append(db.in_transaction)
        try:
            with db:
                db.execute("INSERT INTO t VALUES (2)")
                raise KeyError
        except KeyError:
            pass
        out.append(db.execute("SELECT n FROM t").fetchall())
        db.close()
        return out

    both(run, paths)


def test_total_changes_and_executescript(paths):
    def run(m, path):
        db = m.connect(path)
        db.executescript("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1), (2); UPDATE t SET n = n + 1;")
        out = [db.total_changes, db.in_transaction]
        db.execute("INSERT INTO t VALUES (3)")
        out.append(db.in_transaction)
        cur = db.executescript("INSERT INTO t VALUES (4);")  # commits what was open first
        out += [db.in_transaction, cur.description, cur.fetchall(), db.total_changes]
        out.append(outcome(lambda: db.executescript(b"SELECT 1")))
        db.close()
        db = m.connect(path)
        out.append(db.execute("SELECT count(*) FROM t").fetchone())
        db.close()
        return out

    both(run, paths)


def test_executemany(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER, s TEXT)")
        cur = db.executemany("INSERT INTO t VALUES (?, ?)", iter([(1, "a"), (2, "b"), (3, "c")]))
        out = [cur.rowcount, cur.description, db.in_transaction]
        cur = db.executemany("UPDATE t SET s = ? WHERE n = ?", [("x", 1), ("y", 2), ("z", 9)])
        out.append(cur.rowcount)
        cur = db.executemany("INSERT INTO t VALUES (?, ?)", [])
        out.append(cur.rowcount)
        out.append(outcome(lambda: db.executemany("INSERT INTO t VALUES (?, ?)", [(1,)])))
        db.commit()
        out.append(db.execute("SELECT n, s FROM t ORDER BY n").fetchall())
        db.close()
        return out

    both(run, paths)


def test_a_connection_closed_without_commit_takes_its_transaction_back(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (n INTEGER)")
        db.commit()
        db.execute("INSERT INTO t VALUES (1)")
        del db
        gc.collect()
        db = m.connect(path, timeout=0.5)
        db.execute("INSERT INTO t VALUES (2)")  # nothing holds the file's write transaction
        db.commit()
        out = db.execute("SELECT n FROM t").fetchall()
        db.close()
        return out

    both(run, paths)


def test_a_transaction_is_the_connections_whatever_thread_uses_it(tmp_path):
    db = dbapi2.connect(tmp_path / "q.qsql", check_same_thread=False)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    seen = []
    t = threading.Thread(target=lambda: seen.append((db.in_transaction, db.execute("SELECT count(*) FROM t").fetchone())))
    t.start()
    t.join()
    # the thread saw the connection's own uncommitted row, and the transaction outlived it
    assert seen == [(True, (1,))] and db.in_transaction
    db.commit()
    db.close()


def test_trace_callback(paths):
    def run(m, path):
        db = m.connect(path)
        seen = []
        db.set_trace_callback(seen.append)
        db.execute("CREATE TABLE t (n INTEGER, s TEXT)")
        db.execute("INSERT INTO t VALUES (?, ?)", (1, "it's"))
        db.commit()
        db.execute("SELECT ?, 'x', ?, ?, ?, ?", (b"\x01\xab", 2.5, None, 1 / 3, 1e20))
        db.rollback()
        db.set_trace_callback(None)
        db.execute("SELECT 1")
        db.close()
        return seen

    both(run, paths)


# ---- adapters and converters ----


class Point:
    def __init__(self, x, y):
        self.x, self.y = x, y

    def __conform__(self, protocol):
        if protocol is sqlite3.PrepareProtocol or protocol is dbapi2.PrepareProtocol:
            return f"{self.x};{self.y}"


class Money:
    def __init__(self, cents):
        self.cents = cents


def test_adapters_and_converters(paths):
    def run(m, path):
        m.register_adapter(Money, lambda v: v.cents)
        m.register_converter("point", lambda b: tuple(map(float, b.split(b";"))))
        try:
            db = m.connect(path, detect_types=m.PARSE_COLNAMES)
            out = [db.execute("SELECT ?, ?", (Point(1, 2), Money(250))).fetchone()]
            cur = db.execute('SELECT ? AS "p [point]", ? AS "n [POINT]", NULL AS "z [point]", 1 AS plain', (Point(3, 4), "5;6"))
            out += [cur.fetchone(), [d[0] for d in cur.description]]
            out.append(m.adapt(Money(7)))
            out.append(outcome(lambda: m.adapt(object())))
            db.close()
            return out
        finally:
            del m.adapters[(Money, m.PrepareProtocol)]
            del m.converters["POINT"]

    both(run, paths)


def test_the_default_date_adapters_and_converters(paths):
    def run(m, path):
        db = m.connect(path, detect_types=m.PARSE_COLNAMES)
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            row = db.execute('SELECT ? AS "d [date]", ? AS "t [timestamp]"', (datetime.date(2024, 2, 29), datetime.datetime(2024, 1, 2, 3, 4, 5, 6000))).fetchone()
        db.close()
        return [row, sorted({str(w.category.__name__) for w in caught})]

    both(run, paths)


def test_parse_decltypes(paths):
    def run(m, path):
        m.register_converter("point", lambda b: tuple(int(x) for x in b.split(b";")))
        m.register_converter("number", lambda b: ("number", b))
        db = m.connect(path, detect_types=m.PARSE_DECLTYPES)
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, p point, n number(10), plain TEXT)")
        db.execute("INSERT INTO t VALUES (1, '4;-3', 12, 'x'), (2, NULL, NULL, NULL)")
        out = []
        for sql in [
            "SELECT * FROM t ORDER BY id",
            "SELECT p, p || '' , upper(plain) FROM t ORDER BY id",
            "SELECT q.p AS r FROM (SELECT p FROM t ORDER BY id) q",
            "SELECT a.p, b.n FROM t a JOIN t b ON b.id = a.id ORDER BY a.id",
            "SELECT p, count(*) FROM t GROUP BY p ORDER BY p",
            "SELECT max(n) FROM t",
        ]:
            out.append(db.execute(sql).fetchall())
        db.execute("CREATE VIEW v AS SELECT p, id FROM t")
        out.append(db.execute("SELECT p FROM v ORDER BY id").fetchall())
        db.close()
        # with both, a name in brackets goes first
        db = m.connect(path, detect_types=m.PARSE_DECLTYPES | m.PARSE_COLNAMES)
        db.execute("CREATE TABLE u (p point)")
        db.execute("INSERT INTO u VALUES ('1;2')")
        out.append([(c.description[0][0], c.fetchall()) for c in [db.execute('SELECT p AS "p [number]" FROM u'), db.execute("SELECT p FROM u")]])
        db.close()
        return out

    both(run, paths)


def test_a_statement_can_be_stopped(paths):
    endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c"

    def run(m, path):
        db = m.connect(path, check_same_thread=False)
        db.execute("CREATE TABLE t (n INTEGER)")
        db.execute("INSERT INTO t VALUES (1)")
        db.commit()
        out = []
        stopper = threading.Timer(0.2, db.interrupt)
        stopper.start()
        out.append(outcome(lambda: db.execute(endless).fetchall()))
        stopper.join()
        # what ran then is stopped, not what runs later
        out.append(db.execute("SELECT count(*) FROM t").fetchall())
        calls = []

        def handler():
            calls.append(1)
            return len(calls) >= 3

        db.set_progress_handler(handler, 1000)
        out.append(outcome(lambda: db.execute(endless).fetchall()))
        out.append(len(calls))
        db.set_progress_handler(None, 0)
        out.append(db.execute("SELECT count(*) FROM t").fetchall())
        # a write that is stopped has written nothing
        db.set_progress_handler(lambda: 1, 100)
        out.append(outcome(lambda: db.execute("INSERT INTO t WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 100000) SELECT x FROM c")))
        db.set_progress_handler(None, 100)
        out.append(db.execute("SELECT count(*) FROM t").fetchall())
        db.close()
        return out

    both(run, paths)


def test_a_function_cannot_use_the_database_that_waits_for_it(tmp_path):
    db = dbapi2.connect(tmp_path / "f.qsql", isolation_level=None)
    other = dbapi2.connect(":memory:")
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.create_function("again", 0, lambda: db.execute("SELECT count(*) FROM t").fetchone()[0])
    db.create_function("writes", 0, lambda: db.execute("INSERT INTO t VALUES (2)").rowcount)
    db.create_function("elsewhere", 0, lambda: other.execute("SELECT 7").fetchone()[0])
    for sql in ("SELECT again()", "SELECT writes()", "UPDATE t SET n = writes()"):
        with pytest.raises(dbapi2.OperationalError, match="cannot use the database"):
            db.execute(sql)
    assert db.execute("SELECT elsewhere(), n FROM t").fetchall() == [(7, 1)]
    db.close()
    other.close()


@FUNCTIONS
def test_functions(paths):
    def run(m, path):
        db = m.connect(path)
        db.create_function("plus", 2, lambda a, b: a + b)
        db.create_function("flag", 0, lambda: True)
        db.create_function("fails", 0, lambda: 1 / 0)
        db.create_function("args", -1, lambda *a: len(a))
        out = [db.execute("SELECT plus(1, 2), plus('a', 'b'), flag(), args(), args(1, 2, 3)").fetchone(), outcome(lambda: db.execute("SELECT fails()"))]
        db.create_function("plus", 2, None)
        out.append(outcome(lambda: db.execute("SELECT plus(1, 2)")))
        out.append(outcome(lambda: db.create_function("x", 2000, len)))
        db.close()
        return out

    both(run, paths)


def failure(f):
    """The class and the message of what f() raised."""
    try:
        f()
    except Exception as e:  # noqa: BLE001
        return type(e).__name__, str(e)
    raise AssertionError("nothing was raised")


def fails_alike(f, paths):
    """f(module, path) fails with sqlite3 as with qsql.dbapi2: the same class, and Qsql's message
    says sqlite3's words (it may say more: which function, what the program raised)."""
    if not COMPARED:
        pytest.skip("qsql.dbapi2 is compared with sqlite3 as Python 3.12 and later have it")
    want = failure(lambda: f(sqlite3, paths[sqlite3]))
    got = failure(lambda: f(dbapi2, paths[dbapi2]))
    assert got[0] == want[0] and want[1] in got[1], f"sqlite3 {want!r}\nqsql    {got!r}"


class Joined:
    """An aggregate: the texts of its rows joined by commas, in the order they come."""

    def __init__(self):
        self.rows = []

    def step(self, *args):
        self.rows.append("+".join(str(a) for a in args))

    def finalize(self):
        return ",".join(self.rows)


class Window(Joined):
    """The same over a window: a row leaves the frame as the first of those in it."""

    def inverse(self, *args):
        assert self.rows[0] == "+".join(str(a) for a in args)
        del self.rows[0]

    def value(self):
        return ",".join(self.rows)


def _table(db):
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g TEXT, v TEXT, n INTEGER)")
    db.executemany("INSERT INTO t VALUES (?, ?, ?, ?)", [(1, "x", "b", 2), (2, "y", "a", 1), (3, "x", "c", None), (4, "y", "a", 5), (5, "x", None, 3), (6, "z", "B ", 4)])


def test_aggregates(paths):
    def run(m, path):
        db = m.connect(path)
        _table(db)
        db.create_aggregate("joined", 1, Joined)
        db.create_aggregate("joined_any", -1, Joined)
        out = [
            db.execute("SELECT g, joined(v) FROM t GROUP BY g ORDER BY g").fetchall(),
            db.execute("SELECT g FROM t GROUP BY g HAVING joined(v) LIKE '%,%' ORDER BY joined(v) DESC").fetchall(),
            db.execute("SELECT joined(DISTINCT v), joined(v ORDER BY v DESC), joined(v) FILTER (WHERE n > 1) FROM t").fetchall(),
            db.execute("SELECT joined(v), joined_any(), joined_any(*), joined_any(id, g) FROM t WHERE id > 9").fetchall(),
            db.execute("SELECT joined_any(id, g), joined_any(*) FROM t WHERE id < 3").fetchall(),
            db.execute("SELECT id, (SELECT joined(v) FROM t AS u WHERE u.g = t.g AND u.id <= t.id) FROM t ORDER BY id").fetchall(),
            db.execute("SELECT joined(DISTINCT g) FROM (SELECT g FROM t ORDER BY id)").fetchall(),
            db.execute("SELECT typeof(joined(n)), joined(n) FROM t WHERE n > 2").fetchall(),
        ]
        db.execute("CREATE VIEW per_g AS SELECT g, joined(v) AS j FROM t GROUP BY g")
        out.append(db.execute("SELECT j FROM per_g WHERE g = 'x'").fetchall())
        db.execute("CREATE TABLE seen (j TEXT)")
        db.execute("CREATE TRIGGER t_seen AFTER INSERT ON t BEGIN INSERT INTO seen SELECT joined(v) FROM t WHERE g = NEW.g; END")
        db.execute("INSERT INTO t VALUES (7, 'y', 'z', 0)")
        out.append(db.execute("SELECT j FROM seen").fetchall())
        # it goes before a built-in aggregate of its name, and a function takes its place
        db.create_aggregate("max", 1, Joined)
        out.append(db.execute("SELECT max(g) FROM t WHERE id < 3").fetchall())
        db.create_function("joined", 1, lambda v: v)
        out.append(db.execute("SELECT joined(v) FROM t WHERE id < 3").fetchall())
        out.append(outcome(lambda: db.execute("SELECT joined(v, v) FROM t")))
        db.close()
        return out

    both(run, paths)


def test_what_an_aggregate_raises(paths):
    class Fails(Joined):
        def step(self, *args):
            raise ValueError("no")

    class Bad(Joined):
        def finalize(self):
            raise ValueError("no")

    class Odd(Joined):
        def finalize(self):
            return object()

    class Init(Joined):
        def __init__(self):
            raise ValueError("no")

    class Typed(Joined):
        def finalize(self):
            return [True, 1.5, memoryview(b"ab"), "s"][len(self.rows) % 4]

    def made(m, path, cls):
        db = m.connect(":memory:")
        _table(db)
        db.create_aggregate("a", 1, cls)
        return db

    for cls, sql in [
        (Fails, "SELECT a(v) FROM t"),
        (Bad, "SELECT a(v) FROM t"),
        (Odd, "SELECT a(v) FROM t"),
        (Init, "SELECT a(v) FROM t"),
        (type("NoStep", (), {"finalize": lambda self: 1}), "SELECT a(v) FROM t"),
        (type("NoFinal", (), {"step": lambda self, v: None}), "SELECT a(v) FROM t"),
        (None, "SELECT a(v) FROM t"),
        (5, "SELECT a(v) FROM t"),
        (Joined, "SELECT a(v) OVER () FROM t"),
    ]:
        fails_alike(lambda m, path: made(m, path, cls).execute(sql).fetchall(), paths)

    def quiet(m, path):
        # an instance is made at the first row: a group without rows is NULL, whatever the class
        db = made(m, path, Init)
        out = [db.execute("SELECT a(v) FROM t WHERE id > 9").fetchall()]
        # misplaced as a built-in aggregate is (Qsql words these its own way)
        out += [outcome(lambda: db.execute(sql)) for sql in ["SELECT a(v) FROM t WHERE a(v) = ''", "SELECT a(a(v)) FROM t"]]
        db.create_aggregate("a", 1, Typed)
        out.append(db.execute("SELECT a(v) FROM t WHERE id <= ? GROUP BY id < 0", (1,)).fetchall())
        out.append([db.execute("SELECT a(v) FROM t WHERE id <= ?", (k,)).fetchone() for k in (2, 3, 4)])
        db.close()
        return out

    both(quiet, paths)


def test_the_arguments_of_create_aggregate_and_create_window_function(paths):
    def run(m, path):
        db = m.connect(path)
        out = []
        for call in [
            lambda: db.create_aggregate(1, 1, Joined),
            lambda: db.create_aggregate("a", "1", Joined),
            lambda: db.create_aggregate("a", 1.5, Joined),
            lambda: db.create_aggregate("a", -2, Joined),
            lambda: db.create_aggregate("a", 1001, Joined),
            lambda: db.create_aggregate("a", True, Joined),
            lambda: db.create_window_function(1, 1, Window),
            lambda: db.create_window_function("w", "1", Window),
            lambda: db.create_window_function("w", -2, Window),
            lambda: db.create_window_function("w", 1001, Window),
            lambda: db.create_window_function(name="w", num_params=1, aggregate_class=Window),
            lambda: db.create_collation(1, lambda a, b: 0),
            lambda: db.create_collation("c", 5),
            lambda: db.create_collation(name="c", callable=lambda a, b: 0),
        ]:
            out.append(outcome(call))
        db.close()
        out.append(outcome(lambda: db.create_aggregate("a", 1, Joined)))
        out.append(outcome(lambda: db.create_window_function("w", 1, Window)))
        out.append(outcome(lambda: db.create_collation("c", None)))
        return out

    both(run, paths)


def test_window_functions(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE r (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)")
        db.executemany("INSERT INTO r VALUES (?, ?, ?)", [(1, 1, "a"), (2, 2, "b"), (3, 2, "c"), (4, 4, "d"), (5, 7, "e"), (6, 7, None)])
        db.create_window_function("w", 1, Window)
        out = []
        for frame in [
            "ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            "ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            "ORDER BY k",
            "ORDER BY k RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            "ORDER BY k GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW",
            "PARTITION BY k % 2 ORDER BY id",
            "ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW",
            "ORDER BY k ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE TIES",
            "",
        ]:
            out.append(db.execute(f"SELECT id, w(v) OVER ({frame}) FROM r ORDER BY id").fetchall())
        out.append(db.execute("SELECT w(v) FROM r").fetchall())
        out.append(db.execute("SELECT k, w(min(v)) OVER (ORDER BY k ROWS UNBOUNDED PRECEDING) FROM r GROUP BY k ORDER BY k").fetchall())
        db.create_window_function("w", 1, None)
        out.append(outcome(lambda: db.execute("SELECT w(v) OVER () FROM r")))
        db.close()
        return out

    both(run, paths)


def test_what_a_window_function_raises(paths):
    def made(m, path, cls):
        db = m.connect(":memory:")
        db.execute("CREATE TABLE r (id INTEGER PRIMARY KEY, v TEXT)")
        db.executemany("INSERT INTO r VALUES (?, ?)", [(1, "a"), (2, "b"), (3, "c")])
        db.create_window_function("w", 1, cls)
        return db

    def boom(self, *args):
        raise ValueError("no")

    sql = "SELECT w(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM r"
    for method in ["__init__", "step", "value", "inverse"]:
        cls = type("Boom", (Window,), {method: boom})
        fails_alike(lambda m, path: made(m, path, cls).execute(sql).fetchall(), paths)
        missing = type("Missing", (), {n: getattr(Window, n) for n in ["__init__", "step", "value", "inverse", "finalize"] if n != method})
        if method != "__init__":
            fails_alike(lambda m, path: made(m, path, missing).execute(sql).fetchall(), paths)

    def finalize_ignored(m, path):
        # over a window what finalize() does at the end of a partition is not wanted, as in sqlite3
        db = made(m, path, type("Boom", (Window,), {"finalize": boom}))
        return db.execute(sql).fetchall()

    both(finalize_ignored, paths)


def by_length(a, b):
    return len(a) - len(b)


def reverse(a, b):
    return (a < b) - (a > b)


def test_collations(paths):
    def run(m, path):
        db = m.connect(path)
        db.create_collation("len", by_length)
        db.create_collation("Rev", reverse)
        db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, t TEXT, x)")
        db.executemany("INSERT INTO w VALUES (?, ?, ?)", [(1, "aa", "aa"), (2, "b", 1), (3, "ccc", "zz"), (4, "dd", None), (5, None, b"\x00"), (6, "e", "e"), (7, "A", 2.5)])
        db.execute("CREATE INDEX w_t ON w (t)")
        out = []
        for sql in [
            "SELECT id FROM w WHERE t = 'zz' COLLATE len ORDER BY id",
            "SELECT id FROM w WHERE t COLLATE len < 'zz' ORDER BY id",
            "SELECT id FROM w WHERE t COLLATE len BETWEEN 'z' AND 'zz' ORDER BY id",
            "SELECT id FROM w WHERE t COLLATE len IN ('q', 'qqq') ORDER BY id",
            "SELECT id FROM w WHERE t COLLATE len NOT IN ('q') ORDER BY id",
            "SELECT id FROM w WHERE x IN (SELECT t COLLATE len FROM w WHERE id = 1) ORDER BY id",
            "SELECT id, t IS 'qq' COLLATE len, CASE t COLLATE len WHEN 'q' THEN 1 WHEN 'qq' THEN 2 END, nullif(t COLLATE len, 'q') FROM w ORDER BY id",
            "SELECT id FROM w WHERE x COLLATE len > 'q' ORDER BY id",
            "SELECT 2 < 'a' COLLATE len, x'00' > 'aaaa' COLLATE len, 'b' COLLATE rev < 'a', 'b' COLLATE REV < 'a'",
            "SELECT id FROM w ORDER BY t COLLATE rev",
            "SELECT id FROM w ORDER BY t COLLATE len DESC, id",
            "SELECT t FROM w WHERE id < 3 UNION ALL SELECT 'c' ORDER BY 1 COLLATE rev",
            "SELECT count(*), min(id), max(id) FROM w GROUP BY t COLLATE len ORDER BY 2",
            "SELECT count(*) FROM (SELECT DISTINCT t COLLATE len FROM w)",
            "SELECT count(*) FROM (SELECT t COLLATE len FROM w UNION SELECT 'qq')",
            "SELECT count(*) FROM (SELECT t COLLATE len FROM w EXCEPT SELECT 'q')",
            "SELECT count(DISTINCT t COLLATE len), min(t COLLATE rev), max(t COLLATE rev), max(t COLLATE len) FROM w",
            "SELECT min('aa', 'b' COLLATE len), max('b', 'aa' COLLATE rev), max('aa', 'b', 'cc' COLLATE len)",
            "SELECT group_concat(t, ',' ORDER BY t COLLATE rev) FROM w",
            "SELECT id, count(*) OVER (PARTITION BY t COLLATE len), rank() OVER (ORDER BY t COLLATE len) FROM w ORDER BY id",
            "SELECT id FROM (SELECT id, t COLLATE rev AS t FROM w) WHERE t > 'b' ORDER BY id",
        ]:
            out.append(db.execute(sql).fetchall())
        # taken back, and given again
        db.create_collation("len", None)
        out.append(outcome(lambda: db.execute("SELECT 1 ORDER BY 1 COLLATE len")))
        db.create_collation("len", lambda a, b: by_length(b, a))
        out.append(db.execute("SELECT id FROM w WHERE t IS NOT NULL ORDER BY t COLLATE len, id").fetchall())
        db.close()
        return out

    both(run, paths)


def test_what_a_collation_answers_and_raises(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE s (v TEXT)")
        db.executemany("INSERT INTO s VALUES (?)", [("b",), ("a",), ("c",)])
        out = []
        for answer in [lambda a, b: 2**70 if a > b else -(2**70) if a < b else 0, lambda a, b: "x", lambda a, b: 0.5, lambda a, b: True if a > b else -1 if a < b else False]:
            db.create_collation("c", answer)
            out.append(db.execute("SELECT v FROM s ORDER BY v COLLATE c, v DESC").fetchall())
        db.create_collation("c", lambda a, b: 1 / 0)
        out.append(outcome(lambda: db.execute("SELECT v FROM s ORDER BY v COLLATE c").fetchall()))
        out.append(outcome(lambda: db.execute("SELECT 'a' < 'b' COLLATE c").fetchall()))
        # the next statement does not see it
        out.append(db.execute("SELECT 1").fetchall())
        out.append(outcome(lambda: db.execute("SELECT 1 WHERE 'a' = 'a' COLLATE nope").fetchall()))
        # a program's NOCASE stands for the built-in one, also for a column declared so
        db.execute("CREATE TABLE n (v TEXT COLLATE NOCASE)")
        db.executemany("INSERT INTO n VALUES (?)", [("a",), ("B",), ("c",)])
        db.create_collation("NOCASE", reverse)
        out.append(db.execute("SELECT v FROM n ORDER BY v").fetchall())
        out.append(db.execute("SELECT v FROM n WHERE v > 'B'").fetchall())
        db.close()
        return out

    both(run, paths)
    # taken back, it leaves the built-in one (sqlite3 then has no NOCASE at all)
    db = dbapi2.connect(":memory:")
    db.execute("CREATE TABLE n (v TEXT COLLATE NOCASE)")
    db.executemany("INSERT INTO n VALUES (?)", [("a",), ("B",), ("c",)])
    db.create_collation("NOCASE", reverse)
    db.create_collation("nocase", None)
    assert db.execute("SELECT v FROM n WHERE v > 'B'").fetchall() == [("c",)]
    db.close()


def test_what_a_column_or_an_index_cannot_be_declared_with(tmp_path):
    db = dbapi2.connect(tmp_path / "c.qsql")
    db.create_collation("rev", reverse)
    db.execute("CREATE TABLE t (a TEXT)")
    for sql in ["CREATE TABLE c (a TEXT COLLATE rev)", "CREATE TABLE c (a TEXT COLLATE RTRIM)", "CREATE INDEX t_a ON t (a COLLATE rev)", "ALTER TABLE t ADD COLUMN b TEXT COLLATE rev"]:
        with pytest.raises(dbapi2.OperationalError, match="would need another file format"):
            db.execute(sql)
    with pytest.raises(dbapi2.OperationalError, match="no such collation sequence: nope"):
        db.execute("CREATE TABLE c (a TEXT COLLATE nope)")
    db.close()


def test_what_qsql_does_not_offer_says_so(tmp_path):
    db = dbapi2.connect(":memory:")
    for call in [
        lambda: db.set_authorizer(lambda *a: 0),
        lambda: db.enable_load_extension(True),
        lambda: db.load_extension("x"),
        lambda: db.blobopen("t", "c", 1),
        lambda: db.getlimit(0),
    ]:
        with pytest.raises(dbapi2.NotSupportedError):
            call()
    # taking away what was never there is no error
    db.create_collation("c", None)
    db.set_authorizer(None)
    db.set_progress_handler(None, 0)
    db.enable_load_extension(False)
    db.close()


# ---- opening ----


def test_memory_databases_are_each_their_own(paths):
    def run(m, path):
        a, b = m.connect(":memory:"), m.connect(":memory:")
        a.execute("CREATE TABLE t (n INTEGER)")
        out = [outcome(lambda: b.execute("SELECT * FROM t")).__class__.__name__]
        # a name shared through the URI is one database while a connection has it
        uri = "file:shared_one?mode=memory&cache=shared"
        c, d = m.connect(uri, uri=True), m.connect(uri, uri=True)
        c.execute("CREATE TABLE t (n INTEGER)")
        c.execute("INSERT INTO t VALUES (1)")
        c.commit()
        out.append(d.execute("SELECT n FROM t").fetchall())
        for x in (a, b, c, d):
            x.close()
        e = m.connect(uri, uri=True)
        out.append(outcome(lambda: e.execute("SELECT n FROM t")).__class__.__name__)
        e.close()
        e = m.connect("")
        e.execute("CREATE TABLE t (n INTEGER)")
        e.close()
        return out

    both(run, paths)


def test_opening_what_is_not_there(paths, tmp_path):
    def run(m, path):
        out = []
        for where, uri in [(path + "-missing?mode=ro", True), (path + "-missing?mode=rw", True), (str(tmp_path), False), (path + "?mode=bogus", True), (os.path.join(path + "-no-such-dir", "x.db"), False)]:
            target = "file:" + where.replace("\\", "/") if uri else where
            out.append(outcome(lambda: m.connect(target, uri=uri)))
        return out

    both(run, paths)


def test_an_empty_file_is_an_empty_database(paths):
    def run(m, path):
        fd, name = tempfile.mkstemp(dir=os.path.dirname(path), suffix=".db")
        os.close(fd)
        db = m.connect(name)
        db.execute("CREATE TABLE t (n INTEGER)")
        db.execute("INSERT INTO t VALUES (1)")
        db.commit()
        out = db.execute("SELECT n FROM t").fetchall()
        db.close()
        return out

    both(run, paths)


def test_a_file_that_is_not_qsqls(tmp_path):
    lite = str(tmp_path / "lite.db")
    sqlite3.connect(lite).close()
    with open(lite, "wb") as f:
        f.write(b"SQLite format 3\x00" + bytes(4080))
    with pytest.raises(dbapi2.DatabaseError, match="file is not a database"):
        dbapi2.connect(lite)


def test_paths_of_every_kind(tmp_path):
    for i, path in enumerate([tmp_path / "a.qsql", str(tmp_path / "b.qsql").encode(), "file:" + str(tmp_path / "c d.qsql").replace("\\", "/").replace(" ", "%20")]):
        db = dbapi2.connect(path, uri=i == 2)
        db.execute("CREATE TABLE t (n INTEGER)")
        db.close()
    assert sorted(p.name for p in tmp_path.iterdir()) == ["a.qsql", "b.qsql", "c d.qsql"]


def test_connections_to_one_file_share_it_and_qsql_connect_too(tmp_path):
    path = tmp_path / "q.qsql"
    plain = qsql.connect(path, memory_budget="64M")
    a = dbapi2.connect(path)
    b = dbapi2.connect(str(path))
    assert a._db is b._db is plain.raw
    a.execute("CREATE TABLE t (n INTEGER)")
    a.execute("INSERT INTO t VALUES (1)")
    # a's transaction is a's: plain's thread does not see it, and b's write waits for it
    assert plain.execute("SELECT count(*) FROM t").scalar() == 0
    a.commit()
    assert b.execute("SELECT count(*) FROM t").fetchone() == (1,)
    for c in (a, b, plain):
        c.close()


def test_a_factory_makes_the_connection(tmp_path):
    class Mine(dbapi2.Connection):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            self.mine = True

    db = dbapi2.connect(":memory:", factory=Mine)
    assert isinstance(db, Mine) and db.mine
    db.close()
    with pytest.raises(TypeError):
        dbapi2.connect(":memory:").cursor(factory=lambda con: object())


# ---- read-only ----


def test_read_only_reads_and_refuses_every_write(tmp_path):
    path = str(tmp_path / "q.qsql")
    db = dbapi2.connect(path)
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    db.close()
    before = open(path, "rb").read()
    uri = "file:" + path.replace("\\", "/") + "?mode=ro"
    ro = dbapi2.connect(uri, uri=True)
    assert ro.execute("SELECT n FROM t").fetchall() == [(1,)]
    for sql in ["INSERT INTO t VALUES (2)", "CREATE TABLE u (n INTEGER)", "DROP TABLE t", "UPDATE t SET n = 3", "CHECKPOINT", "VACUUM"]:
        with pytest.raises(dbapi2.OperationalError, match="readonly"):
            ro.execute(sql)
    with pytest.raises(dbapi2.OperationalError, match="readonly"):
        ro.executescript("DELETE FROM t;")
    # another reader, in another process too, may have it at the same time; a writer may not
    code = f"from qsql import dbapi2 as m; db = m.connect({uri!r}, uri=True); print(db.execute('SELECT count(*) FROM t').fetchone()[0])"
    p = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert p.stdout.strip() == "1", p.stderr
    code = f"from qsql import dbapi2 as m\ntry:\n    m.connect({path!r}, timeout=0.2)\nexcept m.OperationalError as e:\n    print('locked' in str(e))"
    p = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert p.stdout.strip() == "True", p.stderr
    # in this process a writer is refused while the file is open read-only
    with pytest.raises(dbapi2.OperationalError, match="locked"):
        dbapi2.connect(path, timeout=0.1)
    ro.close()
    assert open(path, "rb").read() == before


def test_read_only_beside_a_writer_of_this_process(tmp_path):
    path = str(tmp_path / "q.qsql")
    rw = dbapi2.connect(path)
    rw.execute("CREATE TABLE t (n INTEGER)")
    rw.commit()
    ro = dbapi2.connect("file:" + path.replace("\\", "/") + "?mode=ro", uri=True)
    rw.execute("INSERT INTO t VALUES (1)")
    assert ro.execute("SELECT count(*) FROM t").fetchone() == (0,)
    rw.commit()
    assert ro.execute("SELECT count(*) FROM t").fetchone() == (1,)
    with pytest.raises(dbapi2.OperationalError, match="readonly"):
        ro.execute("INSERT INTO t VALUES (2)")
    ro.close()
    rw.close()


def test_a_file_opened_read_only_is_never_written_even_with_a_log_to_replay(tmp_path):
    # a file a killed process left: commits in the log, no checkpoint
    path = str(tmp_path / "q.qsql")
    code = f"import os; from qsql import dbapi2 as m; db = m.connect({path!r}); db.execute('CREATE TABLE t (n INTEGER)'); db.execute('INSERT INTO t VALUES (1)'); db.commit(); os._exit(0)"
    subprocess.run([sys.executable, "-c", code], check=True, timeout=60)
    before = open(path, "rb").read()
    ro = qsql.connect(path, read_only=True)
    assert ro.execute("SELECT n FROM t").rows == [(1,)]
    with pytest.raises(qsql.InvalidError, match="readonly"):
        ro.execute("INSERT INTO t VALUES (2)")
    with pytest.raises(qsql.InvalidError, match="readonly"):
        ro.checkpoint()
    ro.close()
    assert open(path, "rb").read() == before
    with qsql.connect(path) as rw:
        assert rw.execute("SELECT n FROM t").rows == [(1,)]


# ---- copies ----


def test_backup_into_memory_and_into_a_file_while_the_database_is_in_use(tmp_path):
    src = dbapi2.connect(tmp_path / "src.qsql", check_same_thread=False)
    src.execute("CREATE TABLE t (n INTEGER, s TEXT)")
    src.executemany("INSERT INTO t VALUES (?, ?)", [(i, "x" * 200) for i in range(3000)])
    src.commit()
    stop = threading.Event()
    counts = []

    def reader():
        mine = dbapi2.connect(tmp_path / "src.qsql")
        while not stop.is_set():
            counts.append(mine.execute("SELECT count(*) FROM t").fetchone()[0])
        mine.close()

    t = threading.Thread(target=reader)
    t.start()
    # an open transaction of the source is not in the copy, and stays open
    src.execute("INSERT INTO t VALUES (-1, 'uncommitted')")
    calls = []
    memory = dbapi2.connect(":memory:")
    memory.execute("CREATE TABLE old (n INTEGER)")
    src.backup(memory, progress=lambda *a: calls.append(a))
    target = dbapi2.connect(tmp_path / "copy.qsql")
    target.execute("CREATE TABLE old (n INTEGER)")
    target.commit()
    src.backup(target)
    stop.set()
    t.join()
    assert src.in_transaction
    src.rollback()
    for copy in (memory, target):
        assert copy.execute("SELECT count(*), sum(n) FROM t").fetchone() == (3000, sum(range(3000)))
        with pytest.raises(dbapi2.OperationalError):
            copy.execute("SELECT * FROM old")
    assert len(calls) == 1 and calls[0][0] == 101 and calls[0][1] == 0
    assert counts and set(counts) == {3000}
    target.execute("INSERT INTO t VALUES (3000, 'y')")
    target.commit()
    target.close()
    again = dbapi2.connect(tmp_path / "copy.qsql")
    assert again.execute("SELECT count(*) FROM t").fetchone() == (3001,)
    for c in (again, memory, src):
        c.close()
    assert sorted(p.name for p in tmp_path.iterdir()) == ["copy.qsql", "src.qsql"]


def test_backup_refuses_what_sqlite3_refuses(paths):
    def run(m, path):
        db = m.connect(path)
        out = [outcome(lambda: db.backup(db)), outcome(lambda: db.backup(42)), outcome(lambda: db.backup(m.connect(":memory:"), name="other")), outcome(lambda: db.backup(m.connect(":memory:"), progress=5))]
        db.close()
        return out

    both(run, paths)


def test_serialize_and_deserialize(tmp_path):
    db = dbapi2.connect(tmp_path / "q.qsql")
    db.execute("CREATE TABLE t (n INTEGER)")
    db.execute("INSERT INTO t VALUES (1)")
    db.commit()
    image = db.serialize()
    db.execute("INSERT INTO t VALUES (2)")
    db.commit()
    other = dbapi2.connect(":memory:")
    other.deserialize(image)
    assert other.execute("SELECT n FROM t").fetchall() == [(1,)]
    db.deserialize(image)
    db.execute("INSERT INTO t VALUES (3)")
    db.commit()
    assert db.execute("SELECT n FROM t ORDER BY n").fetchall() == [(1,), (3,)]
    db.close()
    other.close()
    # the file was left as it was
    again = dbapi2.connect(tmp_path / "q.qsql")
    assert again.execute("SELECT n FROM t ORDER BY n").fetchall() == [(1,), (2,)]
    again.close()


@MASTER
def test_iterdump_round_trip(paths):
    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, x REAL, b BLOB)")
        db.execute("INSERT INTO t VALUES (1, 'it''s', 1.5, X'00FF'), (2, NULL, -2.0, NULL)")
        db.execute("CREATE INDEX t_s ON t (s)")
        db.commit()
        dump = list(db.iterdump())
        copy = m.connect(":memory:")
        copy.executescript("\n".join(dump))
        out = [dump, copy.execute("SELECT * FROM t ORDER BY id").fetchall()]
        db.close()
        copy.close()
        return out

    both(run, paths)


def test_a_closed_cursor_still_says_what_its_statement_did(paths):
    """SQLAlchemy closes the cursor of an INSERT, UPDATE or DELETE and reads `rowcount`
    afterwards; pandas adds those up for what `to_sql` returns."""

    def run(m, path):
        db = m.connect(path)
        out = []
        cur = db.cursor()
        cur.execute("CREATE TABLE t (a)")
        cur.executemany("INSERT INTO t VALUES (?)", [(1,), (2,), (3,)])
        cur.close()
        out.append((cur.rowcount, cur.description, cur.arraysize))
        cur = db.cursor()
        cur.execute("UPDATE t SET a = a + 1 WHERE a > 1")
        cur.close()
        out.append(cur.rowcount)
        cur = db.cursor()
        cur.execute("SELECT a AS n FROM t")
        cur.close()
        out.append((cur.rowcount, cur.description))
        for call in (cur.fetchone, cur.fetchall, lambda: cur.execute("SELECT 1"), cur.close):
            try:
                out.append(call())
            except Exception as e:  # noqa: BLE001
                out.append((type(e).__name__, str(e)))
        db.close()
        return out

    got = both(run, paths)
    assert got[0][0] == 3 and got[1] == 2


# ---- libraries written for sqlite3 (more of them in test_sqlalchemy_pandas.py) ----


def test_pandas_reads_a_query(paths):
    pd = pytest.importorskip("pandas")

    def run(m, path):
        db = m.connect(path)
        db.execute("CREATE TABLE t (a INTEGER, b TEXT, c REAL)")
        db.executemany("INSERT INTO t VALUES (?, ?, ?)", [(1, "x", 0.5), (2, "y", None)])
        db.commit()
        with warnings.catch_warnings():
            # pandas says it has only tested sqlite3's connections
            warnings.simplefilter("ignore", UserWarning)
            frame = pd.read_sql_query("SELECT a, b, c FROM t WHERE a > ? ORDER BY a", db, params=(0,))
            chunks = [f.values.tolist() for f in pd.read_sql("SELECT a FROM t ORDER BY a", db, chunksize=1)]
        db.close()
        return [list(frame.columns), frame.values.tolist(), [str(t) for t in frame.dtypes], chunks]

    both(run, paths)


@MASTER
def test_pandas_writes_a_frame(paths):
    pd = pytest.importorskip("pandas")

    def run(m, path):
        db = m.connect(path)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)
            pd.DataFrame({"a": [1, 2], "b": ["x", "y"], "c": [0.5, None], "d": [True, False]}).to_sql("t", db, index=False)
            out = pd.read_sql_query("SELECT * FROM t ORDER BY a", db).values.tolist()
        db.close()
        return out

    both(run, paths)


# ---- qsql.connect: what is new there, and nothing that was changed ----


def test_a_result_reads_like_a_cursor(tmp_path):
    db = qsql.connect(tmp_path / "q.qsql")
    db.execute("CREATE TABLE t (n INTEGER)")
    r = db.execute("INSERT INTO t VALUES (1), (2), (3)")
    assert (r.rowcount, r.changes, r.rows) == (3, 3, [(3,)])
    r = db.execute("SELECT n FROM t ORDER BY n")
    assert r.description == [("n", None, None, None, None, None, None)]
    assert r.arraysize == 1 and r.lastrowid is None and r.changes is None
    assert (r.fetchone(), r.fetchmany(), r.fetchall(), r.fetchone(), r.fetchmany(5)) == ((1,), [(2,)], [(3,)], None, [])
    # iterating, len() and rows are what they were, whatever has been fetched
    assert list(r) == [(1,), (2,), (3,)] and len(r) == 3 and r.rowcount == 3
    r.arraysize = 2
    r2 = db.execute("SELECT n FROM t ORDER BY n")
    r2.arraysize = 2
    assert r2.fetchmany() == [(1,), (2,)]
    assert db.cursor().execute("SELECT 1").lastrowid is None
    db.close()


def test_qsql_connect_in_memory_and_read_only(tmp_path):
    a, b = qsql.connect(":memory:"), qsql.connect(":memory:")
    a.execute("CREATE TABLE t (n INTEGER)")
    with pytest.raises(qsql.InvalidError):
        b.execute("SELECT * FROM t")
    assert a.path == ":memory:" and a.status()["storage"]["memory_budget"] == qsql.default_memory_budget()
    a.close()
    b.close()
    path = tmp_path / "q.qsql"
    with pytest.raises(qsql.InvalidError, match="does not exist"):
        qsql.connect(path, read_only=True)
    with qsql.connect(path) as rw:
        rw.execute("CREATE TABLE t (n INTEGER)")
        rw.execute("INSERT INTO t VALUES (1)")
        ro = qsql.connect(path, read_only=True)
        assert ro.execute("SELECT n FROM t").rows == [(1,)]
        for f in [lambda: ro.execute("DELETE FROM t"), ro.begin, ro.vacuum, lambda: ro.executemany("INSERT INTO t VALUES (?)", [(2,)])]:
            with pytest.raises(qsql.InvalidError, match="readonly"):
                f()
        ro.close()
    ro = qsql.connect(path, read_only=True)
    with pytest.raises(qsql.BusyError, match="read-only"):
        qsql.connect(path)
    ro.close()


def test_the_exceptions_of_0_13_still_catch_what_they_caught(tmp_path):
    db = qsql.connect(tmp_path / "q.qsql")
    db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY)")
    db.execute("INSERT INTO t VALUES (1)")
    for sql, kinds in [("SELEC 1", (qsql.InvalidError, ValueError, qsql.Error)), ("INSERT INTO t VALUES (1)", (qsql.InvalidError, ValueError, qsql.Error)), ("COMMIT", (qsql.TransactionError, ValueError, qsql.Error))]:
        with pytest.raises(kinds[0]) as caught:
            db.execute(sql)
        assert all(isinstance(caught.value, k) for k in kinds)
    # what qsql.connect raises for a statement it cannot run is still called InvalidError
    with pytest.raises(qsql.InvalidError) as caught:
        db.execute("SELECT * FROM missing")
    assert type(caught.value).__name__ == "InvalidError"
    db.close()


@CONSTRAINT
@pytest.mark.skipif(sys.version_info < (3, 11), reason="sqlite3 tells its error codes since Python 3.11")
def test_a_violated_constraint_has_the_code_sqlite3_gives_it(tmp_path):
    schema = """
        PRAGMA foreign_keys = ON;
        CREATE TABLE t (id INTEGER PRIMARY KEY, u INTEGER UNIQUE, n INTEGER NOT NULL, c INTEGER CHECK (c >= 0));
        CREATE UNIQUE INDEX tc ON t (c);
        CREATE TABLE w (a TEXT, b INTEGER, PRIMARY KEY (a, b)) WITHOUT ROWID;
        CREATE TABLE k (id INTEGER PRIMARY KEY, t INTEGER REFERENCES t (id));
        CREATE TABLE r (a);
        CREATE TABLE p (a TEXT PRIMARY KEY, b);
        CREATE TABLE e (a);
        CREATE UNIQUE INDEX ee ON e (lower(a));
        INSERT INTO t (id, u, n, c) VALUES (1, 1, 1, 3), (2, 2, 2, 4);
        INSERT INTO w VALUES ('a', 1);
        INSERT INTO k VALUES (1, 1);
        INSERT INTO r (rowid, a) VALUES (1, 1);
        INSERT INTO p VALUES ('x', 1);
        INSERT INTO e VALUES ('A');
    """
    statements = [
        "INSERT INTO t (id, u, n) VALUES (9, 1, 1)",
        "INSERT INTO t (id, u, n) VALUES (1, 5, 1)",
        "UPDATE t SET id = 2 WHERE id = 1",
        "INSERT INTO t (id, u, n, c) VALUES (9, 8, 1, 3)",
        "INSERT INTO w VALUES ('a', 1)",
        "INSERT INTO p VALUES ('x', 2)",
        "INSERT INTO r (rowid, a) VALUES (1, 2)",
        "INSERT INTO e VALUES ('a')",
        "INSERT INTO t (id, u, n) VALUES (9, 7, NULL)",
        "INSERT INTO t (id, u, n, c) VALUES (9, 7, 1, -1)",
        "INSERT INTO k VALUES (2, 99)",
        "DELETE FROM t WHERE id = 1",
    ]

    def told(con):
        con.executescript(schema)
        out = []
        for sql in statements + [None]:
            with pytest.raises(Exception) as raised:
                # (the last one through executemany, whose second row is the one refused)
                con.executemany("INSERT INTO p VALUES (?, ?)", [("y", 1), ("x", 2)]) if sql is None else con.execute(sql)
            e = raised.value
            out.append((sql, type(e).__name__, e.sqlite_errorcode, e.sqlite_errorname, str(e)))
        return out

    ours, theirs = told(dbapi2.connect(str(tmp_path / "codes.qsql"))), told(sqlite3.connect(":memory:"))
    assert ours == theirs
    assert {name for _, _, _, name, _ in ours} == {f"SQLITE_CONSTRAINT_{k}" for k in ("UNIQUE", "PRIMARYKEY", "ROWID", "NOTNULL", "CHECK", "FOREIGNKEY")}
    # a value its column cannot hold is refused as in a STRICT table of SQLite, with that code
    # (which the sqlite3 module of Python 3.12 has no name for); what a trigger's RAISE says
    # is told apart from nothing else, and has the code of constraints in general
    con = dbapi2.connect(str(tmp_path / "more.qsql"))
    con.executescript("CREATE TABLE s (x INTEGER); CREATE TABLE g (x); CREATE TRIGGER g1 BEFORE INSERT ON g BEGIN SELECT RAISE(ABORT, 'not here'); END")
    for sql, code in (("INSERT INTO s VALUES ('x')", (3091, "SQLITE_CONSTRAINT_DATATYPE")), ("INSERT INTO g VALUES (1)", (19, "SQLITE_CONSTRAINT"))):
        with pytest.raises(dbapi2.IntegrityError) as raised:
            con.execute(sql)
        assert (raised.value.sqlite_errorcode, raised.value.sqlite_errorname) == code


def test_a_violated_constraint_is_an_integrity_error_and_still_an_invalid_error(tmp_path):
    db = qsql.connect(tmp_path / "q.qsql")
    db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY)")
    db.execute("INSERT INTO t VALUES (1)")
    with pytest.raises(qsql.IntegrityError) as caught:
        db.execute("INSERT INTO t VALUES (1)")
    assert isinstance(caught.value, qsql.InvalidError) and isinstance(caught.value, ValueError)
    db.close()


# ---- executemany, whose rows are run some hundred at a time ----


def _many(module, how):
    """What `how(connection)` leaves in two tables and the counters, and what it raised."""
    con = module.connect(":memory:")
    con.executescript("CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT UNIQUE); CREATE TABLE b (n INTEGER, v)")
    raised = out = None
    try:
        out = how(module, con)
        if isinstance(out, module.Cursor):
            out = out.rowcount
    except Exception as e:  # noqa: BLE001
        raised = (type(e).__name__, str(e))
    state = (con.in_transaction, con.total_changes, con.execute("SELECT * FROM a ORDER BY id").fetchall(), con.execute("SELECT * FROM b ORDER BY rowid").fetchall())
    con.rollback()
    return out, raised, state, con.execute("SELECT count(*) FROM a").fetchall()


INTO_A = "INSERT INTO a (id, v) VALUES (?, ?)"


def _rows_of_a_table(module, con):
    con.executemany(INTO_A, [(i, str(i)) for i in range(1500)])
    return con.executemany("INSERT INTO b VALUES (?, ?)", con.execute("SELECT id, v FROM a WHERE id % 3 = 0"))


def _watching(module, con):
    """A generator that reads what its own rows left in the table."""

    def rows():
        for i in range(1300):
            yield i, str(con.execute("SELECT count(*), max(id) FROM a").fetchone()) if i % 100 == 7 else f"row {i}"

    return con.executemany(INTO_A, rows())


def _nested(module, con):
    def rows():
        for i in range(700):
            if i % 250 == 3:
                con.executemany("INSERT INTO b VALUES (?, (SELECT count(*) FROM a))", [(i,), (i + 1,)])
            yield i, None

    return con.executemany(INTO_A, rows())


def _committing(module, con):
    def rows():
        for i in range(1200):
            if i == 700:
                con.commit()
            yield i, str(i)

    con.executemany(INTO_A, rows())


def _breaking_off(module, con):
    def rows():
        for i in range(1200):
            if i == 777:
                raise KeyError("no more")
            yield i, str(i)

    con.executemany(INTO_A, rows())


def _without_transaction(module, con):
    con.isolation_level = None
    con.executemany(INTO_A, [(i, str(i % 900)) for i in range(1200)])


def _upsert(module, con):
    return con.executemany("INSERT INTO a VALUES (?, ?) ON CONFLICT (id) DO UPDATE SET v = v || excluded.v", [(i % 400, f"{i},") for i in range(1000)])


def _update_and_delete(module, con):
    con.executemany(INTO_A, [(i, str(i)) for i in range(1000)])
    changed = con.executemany("UPDATE a SET v = v || :x WHERE id BETWEEN :lo AND :hi", [{"lo": i, "hi": i + 2, "x": "!"} for i in range(0, 990, 5)]).rowcount
    return changed, con.executemany("DELETE FROM a WHERE id % 7 = ?", ((i,) for i in range(3))).rowcount


class _Row:
    """A sequence that is neither a list nor a tuple."""

    def __init__(self, *items):
        self.items = items

    def __len__(self):
        return len(self.items)

    def __getitem__(self, i):
        return self.items[i]


@pytest.mark.parametrize(
    "how",
    [
        lambda m, c: c.executemany(INTO_A, [(i, f"row {i}") for i in range(1234)]),
        lambda m, c: c.executemany(INTO_A, ([i, None] for i in range(1001))),
        lambda m, c: c.executemany(INTO_A, []),
        lambda m, c: c.executemany("INSERT INTO b VALUES (?, ?)", [_Row(i, b"x" * i) if i % 5 else (True, str(i)) for i in range(1, 30)]),
        lambda m, c: c.executemany("INSERT INTO b VALUES (?, ?)", [_Row(i, b"x" * i) if i % 5 else (i, bytearray(b"y") * i) for i in range(1, 30)]),
        # the rows before the one that fails stay
        lambda m, c: c.executemany(INTO_A, [(i, str(i % 1100)) for i in range(1300)]),
        lambda m, c: c.executemany("INSERT OR IGNORE INTO a VALUES (?, ?)", [(i, str(i % 1100)) for i in range(1300)]),
        lambda m, c: c.executemany("INSERT OR REPLACE INTO a VALUES (?, ?)", [(i, str(i % 1100)) for i in range(1300)]),
        lambda m, c: c.executemany("INSERT OR ROLLBACK INTO a VALUES (?, ?)", [(i, str(i % 1100)) for i in range(1300)]),
        lambda m, c: c.executemany(INTO_A, [(i, str(i)) if i != 900 else (i,) for i in range(1300)]),
        lambda m, c: c.executemany(INTO_A, [(i, str(i)) if i != 900 else (i, {}) for i in range(1300)]),
        lambda m, c: c.executemany(INTO_A, [(i, str(i)) if i != 900 else 5 for i in range(1300)]),
        lambda m, c: c.executemany("INSERT INTO a VALUES (:id, :v)", [{"id": i, "v": str(i)} for i in range(600)]),
        lambda m, c: c.executemany("INSERT INTO a VALUES (:id, :v)", [{"id": i, "v": str(i)} if i != 550 else {"id": i} for i in range(600)]),
        lambda m, c: c.executemany("INSERT INTO nowhere VALUES (?)", [(1,)]),
        lambda m, c: c.executemany("SELECT ?", [(1,)]),
        lambda m, c: c.executemany(INTO_A, 5),
        lambda m, c: c.executemany("INSERT INTO b VALUES (?, ?)", [(1, "x" * 700_000)] * 5),
        _rows_of_a_table,
        _watching,
        _nested,
        _committing,
        _breaking_off,
        _without_transaction,
        _upsert,
        _update_and_delete,
    ],
)
def test_executemany_does_what_it_does_in_sqlite3(how):
    if not COMPARED:
        pytest.skip("qsql.dbapi2 is compared with sqlite3 as Python 3.12 and later have it")
    mine, theirs = _many(dbapi2, how), _many(sqlite3, how)
    assert mine == theirs

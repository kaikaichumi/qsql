"""The Python interface people use (milestone E13): qsql.connect, results as rows, transactions
that belong to their thread, the exceptions, one opener per file.

    pytest engine/crates/qsql-py/tests        # with the wheel installed
"""

import concurrent.futures
import json
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

import qsql


def toy_model(texts, is_query):
    """Eight numbers from a text's characters: texts that share characters are close."""
    out = []
    for t in texts:
        v = [0.0] * 8
        for ch in t:
            v[ord(ch) % 8] += 1.0
        norm = sum(x * x for x in v) ** 0.5 or 1.0
        out.append([x / norm for x in v])
    return out


@pytest.fixture
def db(tmp_path):
    with qsql.connect(tmp_path / "t.qsql") as connection:
        yield connection


def test_quick_start(db):
    db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept)")
    changed = db.executemany(
        "INSERT INTO notes VALUES (?, ?, ?)",
        [(1, "人事", "颱風來襲時停班停課的標準"), (2, "財務", "營業稅申報期限與延期的條件"), (3, "人事", "請假規則與停班補班")],
    )
    assert changed == 3
    found = db.execute("SELECT id, score FROM retrieve(notes_ri, text => ?) LIMIT 5", ("停班停課",))
    assert found.columns == ["id", "score"]
    assert [row[0] for row in found] == [1, 3]
    assert found.strategy and found.eligible == 3 and isinstance(found.plan, dict)
    # a condition on the table applies before the top k
    only = db.execute("SELECT id FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5", ("申報 停班", "財務"))
    assert only.rows == [(2,)] and only.eligible == 1


def test_values_come_back_as_python_values(db):
    db.execute("CREATE TABLE v (id INTEGER PRIMARY KEY, flag BOOLEAN, n INTEGER, x REAL, s TEXT, b BLOB, e VECTOR(3), j JSON)")
    row = (1, True, 2**62, 1.5, "繁體中文 ✓", b"\x00\xff\x10", [0.5, -1.0, 2.0], json.dumps({"k": [1, "二", None]}, ensure_ascii=False))
    assert db.execute("INSERT INTO v VALUES (?, ?, ?, ?, ?, ?, ?, ?)", row).rowcount == 1
    db.execute("INSERT INTO v (id) VALUES (2)")
    got = db.execute("SELECT * FROM v ORDER BY id")
    assert got.columns == ["id", "flag", "n", "x", "s", "b", "e", "j"]
    assert got[0] == (1, True, 2**62, 1.5, "繁體中文 ✓", b"\x00\xff\x10", [0.5, -1.0, 2.0], {"k": [1, "二", None]})
    assert [type(v) for v in got[0]] == [int, bool, int, float, str, bytes, list, dict]
    assert got[1] == (2, None, None, None, None, None, None, None)
    # the same through the parameters the engine has always taken
    assert db.execute("SELECT s FROM v WHERE id = $1", [1]).scalar() == "繁體中文 ✓"
    assert db.execute("SELECT count(*) FROM v").scalar() == 2
    assert db.execute("SELECT id FROM v WHERE id > ?", (9,)).first() is None
    assert got.dicts()[1]["s"] is None and len(got) == 2
    # a text of several statements: the last one's result, or every one's
    assert db.execute("SELECT 1; SELECT 2, 3").rows == [(2, 3)]
    assert [r.rows for r in db.execute_all("SELECT 1; SELECT 2, 3")] == [[(1,)], [(2, 3)]]


def test_a_model_written_in_python(db):
    db.register_embedder("toy", 8, toy_model)
    db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy'")
    db.executemany("INSERT INTO docs VALUES (?, ?)", [(i, f"第 {i} 份文件談{'颱風' if i % 2 else '稅務'}") for i in range(20)])
    status = db.retrieval_indexes()[0]
    assert (status["name"], status["chunks"], status["current"], status["pending"]) == ("docs_ri", 20, 20, 0)
    hybrid = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 5", ("颱風",))
    assert len(hybrid) == 5 and all(i % 2 == 1 for (i,) in hybrid)
    by_vector = db.execute("SELECT id FROM retrieve(docs_ri, vector => ?, model => 'toy') LIMIT 3", (toy_model(["颱風"], True)[0],))
    assert len(by_vector) == 3
    assert db.embed_pending() == {"filled": 0, "embedded": 0, "failed": 0, "waiting": 0, "outage": False}
    db.check()


class Flaky:
    """toy_model, which fails while `down` is set, and for texts holding `poison`. `error` is
    what it raises while down: ConnectionError is Python's word for "no answer"."""

    def __init__(self, error=ConnectionError, poison=None):
        self.down = False
        self.calls = 0
        self.error = error
        self.poison = poison

    def __call__(self, texts, is_query):
        self.calls += 1
        if self.down:
            raise self.error("the model is down")
        if self.poison and any(self.poison in t for t in texts):
            raise ValueError(f"cannot embed a text holding {self.poison}")
        return toy_model(texts, is_query)


def test_a_query_is_answered_from_the_text_alone_while_the_model_fails(db):
    model = Flaky()
    db.register_embedder("toy", 8, model)
    db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy'")
    db.executemany("INSERT INTO docs VALUES (?, ?)", [(1, "颱風假的規定"), (2, "營業稅申報期限"), (3, "停班停課標準")])
    full = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("停班",))
    assert full.fallback is None and full.plan["method"] == "hybrid"

    model.down = True
    asked = model.calls
    found = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("停課",))
    assert found.rows == [(3,)] and found.plan["method"] == "bm25"
    assert found.fallback.startswith("answered from the text alone") and "the model is down" in found.fallback
    assert found.strategy.startswith(found.fallback)
    # the model gave no answer: the queries right after it are answered without calling it
    # (every query once called it, and waited for it when it was slow to fail)
    after = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("颱風假",))
    assert after.rows == [(1,)] and "not asked again yet" in after.fallback and "the model is down" in after.fallback
    # asking for a channel by name is not answered by another one
    with pytest.raises(qsql.InvalidError, match="mode => 'hybrid'"):
        db.execute("SELECT id FROM retrieve(docs_ri, text => ?, mode => 'hybrid') LIMIT 3", ("停課",))
    assert db.execute("SELECT id FROM retrieve(docs_ri, text => ?, mode => 'lexical') LIMIT 3", ("停課",)).fallback is None
    assert db.execute("SELECT 1").fallback is None
    assert model.calls == asked + 1

    # it answers again, and is used once the pause (a second) is over
    model.down = False
    time.sleep(1.1)
    again = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("停課",))
    assert again.fallback is None and again.plan["method"] == "hybrid" and model.calls == asked + 2

    # any other exception may be about the text it was given, and says nothing about the next
    refusing = Flaky(error=RuntimeError)
    db.register_embedder("toy", 8, refusing)
    refusing.down = True
    for text in ("申報", "期限"):
        assert "failed on the query text" in db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", (text,)).fallback
    assert refusing.calls == 2


def test_texts_a_model_rejects_and_a_model_that_gives_no_answer(tmp_path):
    """What waits for a vector when the model fails: rejected texts are marked as failed
    however many they are (nearly all of a batch once looked like a model that is down, and
    waited); a model that gives no answer is asked once, and nothing is marked."""
    model = Flaky(poison="壞")
    with qsql.connect(tmp_path / "t.qsql", background=False) as db:
        db.register_embedder("toy", 8, model)
        db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)")
        db.execute("CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy' ASYNC")
        db.executemany("INSERT INTO docs VALUES (?, ?)", [(i, "颱風動態" if i in (20, 50) else f"壞掉的第{i}份") for i in range(64)])
        assert db.embed_pending() == {"filled": 0, "embedded": 2, "failed": 62, "waiting": 0, "outage": False}
        status = db.retrieval_indexes()[0]
        assert (status["current"], status["pending"], status["failed"]) == (2, 0, 62) and "壞" in status["last_error"]

        db.executemany("INSERT INTO docs VALUES (?, ?)", [(100 + i, f"第{i}份地震速報") for i in range(40)])
        model.down = True                      # ConnectionError: no answer
        asked = model.calls
        assert db.embed_pending() == {"filled": 0, "embedded": 0, "failed": 0, "waiting": 40, "outage": True}
        assert model.calls == asked + 1
        model.error = RuntimeError             # fails whatever it is sent, the canary too
        asked = model.calls
        assert db.embed_pending()["outage"] and model.calls == asked + 5
        assert db.retrieval_indexes()[0]["failed"] == 62
        model.down = False
        assert db.embed_pending() == {"filled": 0, "embedded": 40, "failed": 0, "waiting": 0, "outage": False}
        db.check()


def test_a_commit_that_a_model_fails_leaves_nothing_open_that_the_caller_did_not_open(db):
    model = Flaky()
    db.register_embedder("toy", 8, model)
    db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'toy'")
    model.down = True

    # a statement by itself: nothing written, no transaction, and the message says so
    with pytest.raises(qsql.InvalidError) as e:
        db.execute("INSERT INTO docs VALUES (1, '颱風假的規定')")
    assert str(e.value).endswith("the statement was not applied") and "still open" not in str(e.value)
    assert not db.in_transaction

    # executemany and `with` open their own transaction: they take it back (executemany once
    # left it open, and the statements after it ran inside it without being committed)
    with pytest.raises(qsql.InvalidError) as e:
        db.executemany("INSERT INTO docs VALUES (?, ?)", [(2, "營業稅申報期限"), (3, "停班停課標準")])
    assert str(e.value).endswith("the transaction was rolled back") and "still open" not in str(e.value)
    assert not db.in_transaction
    with pytest.raises(qsql.InvalidError) as e:
        db.cursor().executemany("INSERT INTO docs VALUES (?, ?)", [(2, "營業稅申報期限")])
    assert str(e.value).endswith("the transaction was rolled back") and not db.in_transaction
    with pytest.raises(qsql.InvalidError) as e:
        with db.transaction():
            db.execute("INSERT INTO docs VALUES (4, '請假規則')")
    assert str(e.value).endswith("the transaction was rolled back") and not db.in_transaction

    # executemany inside the caller's transaction leaves it to the caller
    db.begin()
    db.executemany("INSERT INTO docs VALUES (?, ?)", [(5, "補班補課安排")])
    assert db.in_transaction
    # a transaction the caller opened stays open at a failed COMMIT: commit again later
    with pytest.raises(qsql.InvalidError, match="still open"):
        db.commit()
    assert db.in_transaction and db.execute("SELECT count(*) FROM docs").scalar() == 1
    model.down = False
    db.commit()
    assert not db.in_transaction
    assert db.execute("SELECT id FROM docs").rows == [(5,)]
    # after the failures, a statement by itself commits by itself again
    db.execute("INSERT INTO docs VALUES (6, '遠距辦公')")
    assert not db.in_transaction and db.execute("SELECT count(*) FROM docs").scalar() == 2
    db.check()


def test_transactions(db):
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)")
    with db.transaction():
        db.execute("INSERT INTO t VALUES (1, 'kept')")
        assert db.in_transaction
    assert not db.in_transaction
    with pytest.raises(ZeroDivisionError):
        with db.transaction():
            db.execute("INSERT INTO t VALUES (2, 'taken back')")
            1 / 0
    assert db.execute("SELECT id FROM t").rows == [(1,)]
    # an executemany is one transaction: a row that cannot go in takes the others with it
    with pytest.raises(qsql.InvalidError):
        db.executemany("INSERT INTO t VALUES (?, ?)", [(3, "a"), (1, "the key is taken"), (4, "b")])
    assert db.execute("SELECT count(*) FROM t").scalar() == 1
    db.begin()
    with pytest.raises(qsql.TransactionError):
        db.begin()
    db.execute("INSERT INTO t VALUES (5, 'x')")
    db.rollback()
    db.commit()  # nothing open: nothing to do
    db.rollback()
    assert db.execute("SELECT count(*) FROM t").scalar() == 1


def test_errors_are_the_packages_and_the_builtin_ones(db):
    with pytest.raises(qsql.InvalidError) as e:
        db.execute("SELEKT 1")
    assert isinstance(e.value, (qsql.Error, ValueError)) and "expected a statement" in str(e.value)
    with pytest.raises(ValueError):
        db.execute("SELECT * FROM nowhere")
    with pytest.raises(qsql.InvalidError):
        db.execute("SELECT ?, ?", (1,))
    with pytest.raises(qsql.InvalidError):
        db.register_http_embedder("m", 8, "ftp://example.com/v1/embeddings")
    with pytest.raises(qsql.InvalidError):
        db.register_http_embedder("m", 8, "https://example.com/v1/embeddings", ca="no-such-file.pem")
    # nothing is contacted until a text is embedded
    db.register_http_embedder("hosted", 8, "https://example.com/v1/embeddings", model="some-model", api_key="k", headers={"X-Team": "search"}, ca="bundled", timeout=5, query_timeout=2)
    for bad in ({"timeout": 0}, {"query_timeout": 0}, {"query_timeout": -1}):
        with pytest.raises(ValueError, match="positive"):
            db.register_http_embedder("hosted", 8, "https://example.com/v1/embeddings", **bad)
    assert issubclass(qsql.CorruptError, qsql.StorageError) and issubclass(qsql.StorageError, RuntimeError)


def test_threads_share_a_connection_and_a_file(tmp_path):
    path = tmp_path / "shared.qsql"
    main = qsql.connect(path)
    main.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, who TEXT)")
    errors = []

    def worker(w, connection):
        try:
            mine = connection or qsql.connect(path)  # a connection of its own to the same open file
            for i in range(100):
                mine.execute("INSERT INTO t VALUES (?, ?)", (w * 1000 + i, f"w{w}"))
            if connection is None:
                mine.close()
        except Exception as e:  # noqa: BLE001
            errors.append(e)

    threads = [threading.Thread(target=worker, args=(w, main if w % 2 else None)) for w in range(1, 7)]
    for t in threads:
        t.start()
    # meanwhile: transactions here, every other one taken back
    kept = 0
    for round_ in range(30):
        main.begin()
        main.execute("INSERT INTO t VALUES (?, 'main')", (round_,))
        if round_ % 2:
            main.rollback()
        else:
            main.commit()
            kept += 1
    for t in threads:
        t.join()
    assert not errors, errors
    assert main.execute("SELECT count(*) FROM t WHERE who <> 'main'").scalar() == 600
    assert main.execute("SELECT count(*) FROM t WHERE who = 'main'").scalar() == kept
    main.close()


def test_a_statement_waits_for_another_threads_transaction_and_gives_up(tmp_path):
    db = qsql.connect(tmp_path / "busy.qsql", busy_timeout=0.3)
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
    db.begin()
    db.execute("INSERT INTO t VALUES (1)")
    seen = {}

    def other():
        seen["reads"] = db.execute("SELECT count(*) FROM t").scalar()  # the committed state, at once
        try:
            db.execute("INSERT INTO t VALUES (2)")
        except qsql.BusyError as e:
            seen["error"] = str(e)

    t = threading.Thread(target=other)
    t.start()
    t.join()
    assert seen["reads"] == 0 and seen["error"].startswith("the database is busy")
    db.commit()
    assert db.execute("SELECT id FROM t").rows == [(1,)]
    db.close()


def test_a_thread_that_ends_inside_its_transaction_does_not_keep_the_others_out(tmp_path):
    # A transaction belongs to the thread that began it, and when that thread has ended nobody
    # is left who could end the transaction: it is rolled back. It used to stay open, and
    # every write of another thread failed as busy until the process ended.
    db = qsql.connect(tmp_path / "gone.qsql", busy_timeout=2.0)
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")

    def leaves_it_open(i, fails):
        try:
            db.begin()
            db.execute("INSERT INTO t VALUES (?)", (i,))
            if fails:
                raise RuntimeError("something else went wrong before the commit")
        except RuntimeError:
            pass

    for i, fails in ((1, False), (2, True)):
        t = threading.Thread(target=leaves_it_open, args=(i, fails))
        t.start()
        t.join()
        db.execute("INSERT INTO t VALUES (?)", (10 + i,))
    assert not db.in_transaction
    assert db.execute("SELECT id FROM t ORDER BY id").rows == [(11,), (12,)]
    # a thread that is still there keeps its transaction, as before: here one of a pool
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        pool.submit(leaves_it_open, 3, False).result()
        with pytest.raises(qsql.BusyError):
            db.execute("INSERT INTO t VALUES (13)")
        pool.submit(db.commit).result()
    assert db.execute("SELECT id FROM t ORDER BY id").rows == [(3,), (11,), (12,)]
    db.close()


def test_one_opener_per_process_and_any_number_of_processes(tmp_path):
    path = tmp_path / "one.qsql"
    a = qsql.connect(path)
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
    # in this process: another connection to the same open database, however the path is written
    b = qsql.connect(str(path).upper() if sys.platform == "win32" else tmp_path / "." / "one.qsql")
    b.execute("INSERT INTO t VALUES (1)")
    assert a.execute("SELECT count(*) FROM t").scalar() == 1
    assert a.raw is b.raw
    with pytest.raises(qsql.InvalidError):
        qsql.connect(path, memory_budget=64 << 20)
    # the low-level class opens files itself: a second opener in this process is refused
    with pytest.raises(qsql.BusyError):
        qsql.Database.open(str(path))
    # another process opens it, reads it and writes it (0.15), and this one sees its commit
    child = subprocess.run([sys.executable, "-c", "import sys, qsql\ndb = qsql.connect(sys.argv[1])\nprint(db.execute('SELECT count(*) FROM t').scalar())\ndb.execute('INSERT INTO t VALUES (2)')\ndb.commit()", str(path)], capture_output=True, text=True)
    assert child.returncode == 0 and child.stdout.strip() == "1", child.stderr
    assert a.execute("SELECT count(*) FROM t").scalar() == 2
    a.close()
    with pytest.raises(qsql.InvalidError):
        a.execute("SELECT 1")
    assert b.execute("SELECT count(*) FROM t").scalar() == 2, "the file stays open for the other connection"
    b.close()
    # closed by its last connection: anyone may open it now
    child = subprocess.run([sys.executable, "-c", "import sys, qsql\nprint(qsql.connect(sys.argv[1]).execute('SELECT count(*) FROM t').scalar())", str(path)], capture_output=True, text=True)
    assert child.stdout.strip() == "2", child.stderr
    with pytest.raises(qsql.InvalidError):
        qsql.connect(tmp_path / "missing.qsql", create=False)


def test_a_database_has_a_memory_budget_unless_it_is_told_to_have_none(tmp_path):
    path = tmp_path / "m.qsql"
    default = qsql.default_memory_budget()
    assert 32 << 20 <= default <= 1 << 30
    # a gibibyte, or a quarter of the machine's memory: nothing a database of a few rows notices
    with qsql.connect(path) as db:
        assert db.status()["storage"]["memory_budget"] == default
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
        db.executemany("INSERT INTO t VALUES (?, ?)", [(i, "颱風" * 50) for i in range(300)])
    for given, wanted in (("unlimited", None), ("64MB", 64 << 20), (" 1.5g ", 3 << 29), ("268435456", 1 << 28), (48 << 20, 48 << 20), (None, default)):
        with qsql.connect(path, memory_budget=given) as db:
            assert db.status()["storage"]["memory_budget"] == wanted, given
            assert db.execute("SELECT count(*), sum(length(body)) FROM t").first() == (300, 30000)
    for bad in ("lots", "2T", "", "1.5", -1, 1.5, True):
        with pytest.raises(qsql.InvalidError, match="unlimited"):
            qsql.connect(path, memory_budget=bad)
    # the default named in bytes is the default: one more connection to the same open database
    with qsql.connect(path) as a, qsql.connect(path, memory_budget=default) as b:
        assert a.raw is b.raw
        with pytest.raises(qsql.InvalidError, match="already open in this process with .*'memory_budget': %d.*'memory_budget': 'unlimited'" % default):
            qsql.connect(path, memory_budget="unlimited")


def test_a_file_gives_back_the_room_of_rows_that_are_gone(tmp_path):
    path = tmp_path / "v.qsql"

    def fill(db, start):
        db.executemany("INSERT INTO notes VALUES (?, ?)", [(i, "長文" * 2000 + str(i)) for i in range(start, start + 400)])
        db.checkpoint()
        db.execute("DELETE FROM notes WHERE id % 5 > 0")
        db.checkpoint()

    def sums(db):
        return db.execute("SELECT count(*), sum(id), sum(length(body)) FROM notes").rows

    # as it was: the file keeps its size
    with qsql.connect(path, keep_free_pages=True) as db:
        db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
        fill(db, 0)
        full, held = path.stat().st_size, sums(db)
        assert held[0][0] == 80
    assert path.stat().st_size == full

    with qsql.connect(path, keep_free_pages=True) as db:
        # asked for: with a transaction open, whose rows stay what they are
        with db.transaction():
            db.execute("INSERT INTO notes VALUES (-1, 'not yet committed')")
            freed = db.vacuum()
            assert freed == full - path.stat().st_size and freed > full // 2
            assert sums(db)[0][0] == 81
        assert db.execute("SELECT body FROM notes WHERE id = -1").rows == [("not yet committed",)]
        db.execute("DELETE FROM notes WHERE id = -1")
        assert sums(db) == held
        db.check()
        # in SQL, and there is next to nothing left to give back
        again = db.execute("VACUUM")
        assert again.columns == ["freed_bytes"] and again.rows[0][0] < 1 << 20
        small = path.stat().st_size
        fill(db, 1000)
        grown, held = path.stat().st_size, sums(db)
        assert grown > 2 * small
    assert path.stat().st_size == grown

    # a session that only reads leaves the file as it is, byte for byte; a transaction
    # that is committed after reading, and statements that find no row, are no more
    before = path.read_bytes()
    with qsql.connect(path) as db:
        assert sums(db) == held
        db.check()
        with db.transaction():
            assert sums(db) == held
        db.begin()
        db.commit()
        assert db.execute("DELETE FROM notes WHERE id = -777").rowcount == 0
        assert db.execute("UPDATE notes SET body = 'x' WHERE id = -777").rowcount == 0
        db.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)")
        assert db.status()["storage"]["wal_bytes_since_checkpoint"] == 0
    assert path.read_bytes() == before
    del before
    # and by itself when a session that wrote to it closes
    with qsql.connect(path) as db:
        db.execute("INSERT INTO notes VALUES (-2, 'one more row')")
        db.execute("DELETE FROM notes WHERE id = -2")
        assert sums(db) == held
    closed = path.stat().st_size
    assert closed < grown * 2 // 3
    with qsql.connect(path) as db:
        assert sums(db) == held
        db.check()
    assert path.stat().st_size == closed


def test_vacuum_leaves_a_file_that_has_nothing_to_give_as_it_is(tmp_path):
    path = tmp_path / "full.qsql"
    with qsql.connect(path, keep_free_pages=True) as db:
        # a new file, then one with rows and nothing deleted: never longer afterwards
        for rows in (0, 60, 600):
            if rows:
                db.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)")
                db.executemany("INSERT OR REPLACE INTO notes VALUES (?, ?)", [(i, "一列文字" * (1 + i % 300)) for i in range(rows)])
            db.checkpoint()
            size = path.stat().st_size
            for _ in range(4):
                freed = db.vacuum()
                assert path.stat().st_size <= size and freed == size - path.stat().st_size
                size = path.stat().st_size
            assert db.vacuum() == 0 and db.execute("VACUUM").rows == [(0,)] and path.stat().st_size == size
        assert db.execute("SELECT count(*) FROM notes").scalar() == 600
        # with changes that no checkpoint has written yet: what it says is what the file lost
        for change in ("DELETE FROM notes WHERE id % 2 = 0", "UPDATE notes SET body = body || body WHERE id % 3 = 0", "DELETE FROM notes WHERE id < 500"):
            db.execute(change)
            size = path.stat().st_size
            assert db.vacuum() == max(0, size - path.stat().st_size), change
        db.check()


def test_a_file_of_0_13_is_read_as_it_is_and_vacuum_writes_it_as_this_version_does(tmp_path):
    # a file the engine of 0.13.0 wrote (the fixture of the engine's own upgrade tests), and
    # what 0.13.0 answered from it (qsql-core/tests/data/make/make_e11_fixture.rs printed it)
    source = Path(__file__).resolve().parents[2] / "qsql-core" / "tests" / "data" / "e11_clean.qsql"
    if not source.exists():
        pytest.skip("the engine's fixtures are not beside this package")
    path = tmp_path / "from_0_13.qsql"
    shutil.copyfile(source, path)
    written = path.stat().st_size

    def vector(k):
        return [((k * k + k * 37 + d * 29 + d * d * k) % 211) / 211.0 for d in range(8)]

    def answers(db):
        return (
            db.execute("SELECT count(*), sum(length(body)), max(length(body)) FROM papers").rows,
            db.execute("SELECT id, score FROM retrieve(papers_ri, text => '颱風 w17 詞5') LIMIT 4").rows,
            db.execute("SELECT id, score FROM retrieve(papers_ri, vector => ?) LIMIT 4", (vector(77),)).rows,
            db.execute("SELECT id FROM retrieve(papers_ri, text => '所得稅 w123', vector => ?) LIMIT 5", (vector(9),)).rows,
            db.execute("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3").rows,
        )

    told = (
        [(54, 137443, 12778)],
        [(56, 4.302324430421835), (21, 4.275796924404506), (46, 4.089326762976012), (12, 2.7092389447515104)],
        [(43, 0.5326221585273743), (19, 0.6143064498901367), (1, 0.6357957124710083), (42, 0.6420007944107056)],
        [(31,), (2,), (33,), (19,), (16,)],
        [(15, 30.625157784659933), (16, 30.625157784659933), (1, 4.1004791322106495)],
    )
    # opened, read and closed, the file is the one 0.13.0 left (which 0.13.0 still opens),
    # though more than a fifth of its pages are free: a session that only read writes nothing
    for options in ({}, {"keep_free_pages": True}, {"memory_budget": 4 << 20}):
        with qsql.connect(path, **options) as db:
            storage = db.status()["storage"]
            assert storage["older_layouts"] is True and (storage["pages"] - storage["used_pages"]) * 5 > storage["pages"]
            assert answers(db) == told
            db.check()
        assert path.read_bytes() == source.read_bytes()

    with qsql.connect(path) as db:
        freed = db.vacuum()
        assert freed == written - path.stat().st_size and freed > written // 4
        assert db.status()["storage"]["older_layouts"] is False
        assert answers(db) == told
        assert db.vacuum() == 0
        db.check()
    small = path.stat().st_size

    with qsql.connect(path) as db:
        assert db.status()["storage"]["older_layouts"] is False and answers(db) == told
        # and it is written to like a file this version made
        db.execute("INSERT INTO papers VALUES (?, ?, ?, ?, ?)", (700, "之後 寫入 的 論文", "zznewpaper 的 內容 " * 500, vector(700), "t9"))
        db.execute("UPDATE papers SET body = body || ' zznewpaper' WHERE id = 499")
        assert db.execute("SELECT id FROM retrieve(papers_ri, text => 'zznewpaper') ORDER BY id LIMIT 9").rows == [(499,), (700,)]
        db.execute("DELETE FROM papers WHERE id IN (499, 700)")
        assert answers(db)[0] == [(53, 137443 - 12753, 12778)]
        db.check()
    # and is hardly longer for it once it is closed (some pages that its checkpoint took): what
    # the session logged is not in the file
    assert path.stat().st_size <= small + (1 << 18)


def test_a_database_that_holds_little_is_a_small_file(tmp_path):
    # (until 0.14.0 a new database was a megabyte: its log began in a segment of one)
    path = tmp_path / "small.qsql"
    with qsql.connect(path) as db:
        assert path.stat().st_size <= 128 << 10
        db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
        db.executemany("INSERT INTO notes VALUES (?, ?)", [(i, f"note {i} with a few words") for i in range(50)])
    assert path.stat().st_size <= 192 << 10
    # written to for a while, more than a megabyte of log: longer while it is open, not after
    with qsql.connect(path) as db:
        for r in range(2000):
            db.execute("UPDATE notes SET body = ? WHERE id = ?", (f"{r} " + "x" * 700, r % 50))
        assert path.stat().st_size > 1 << 20
    assert path.stat().st_size <= 256 << 10
    with qsql.connect(path) as db:
        assert db.execute("SELECT count(*), sum(length(body)) FROM notes").rows == [(50, sum(len(f"{r} ") + 700 for r in range(1950, 2000)))]
        assert db.vacuum() == 0
        db.check()
    assert path.stat().st_size <= 256 << 10


def test_a_cursor_for_code_that_wants_one(db):
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)")
    cur = db.cursor()
    assert cur.executemany("INSERT INTO t VALUES (?, ?)", [(i, str(i)) for i in range(5)]).rowcount == 5
    cur.execute("SELECT id, s FROM t ORDER BY id")
    assert [d[0] for d in cur.description] == ["id", "s"]
    assert cur.fetchone() == (0, "0") and cur.fetchmany(2) == [(1, "1"), (2, "2")] and cur.fetchall() == [(3, "3"), (4, "4")]
    assert cur.fetchone() is None
    assert (qsql.apilevel, qsql.paramstyle) == ("2.0", "qmark")


def test_functions_aggregates_and_collations_of_the_program(db):
    db.execute("CREATE TABLE s (g TEXT, n INTEGER)")
    db.executemany("INSERT INTO s VALUES (?, ?)", [("a", 1), ("b", 2), ("a", 3), ("b", 4), ("c", 5)])

    class Spread:
        def __init__(self):
            self.values = []

        def step(self, n):
            self.values.append(n)

        def inverse(self, n):
            self.values.remove(n)

        def value(self):
            return max(self.values) - min(self.values) if self.values else None

        finalize = value

    db.create_function("twice", 1, lambda n: 2 * n)
    db.create_aggregate("spread", 1, Spread)
    assert db.execute("SELECT g, spread(twice(n)) FROM s GROUP BY g ORDER BY g").fetchall() == [("a", 4), ("b", 4), ("c", 0)]
    with pytest.raises(qsql.InvalidError, match="spread\\(\\) may not be used as a window function"):
        db.execute("SELECT spread(n) OVER () FROM s")
    db.create_window_function("spread", 1, Spread)
    assert db.execute("SELECT spread(n) OVER (ORDER BY n ROWS 1 PRECEDING) FROM s ORDER BY n").fetchall() == [(0,), (1,), (1,), (1,), (1,)]
    db.create_collation("backwards", lambda a, b: (a < b) - (a > b))
    assert db.execute("SELECT g FROM s GROUP BY g ORDER BY g COLLATE backwards").fetchall() == [("c",), ("b",), ("a",)]
    # what a collation raises is raised by the statement; what an aggregate raises fails it
    db.create_collation("broken", lambda a, b: 1 / 0)
    with pytest.raises(ZeroDivisionError):
        db.execute("SELECT g FROM s ORDER BY g COLLATE broken")
    db.create_aggregate("spread", 1, lambda: 1 / 0)
    with pytest.raises(qsql.InvalidError, match="spread\\(\\): user-defined aggregate's '__init__' method raised error: ZeroDivisionError"):
        db.execute("SELECT spread(n) FROM s")
    for name in ("twice", "spread"):
        db.create_function(name, 1, None)
    db.create_collation("backwards", None)
    with pytest.raises(qsql.InvalidError, match="no such collation sequence: backwards"):
        db.execute("SELECT g FROM s ORDER BY g COLLATE backwards")


def test_the_low_level_class_is_still_there(tmp_path):
    db = qsql.Database.create(str(tmp_path / "low.qsql"), 0, [], "zh_tw", "tenant")
    assert json.loads(db.sql("SELECT 1 + 1"))[-1]["rows"] == [[2]]
    assert qsql.analyze("zh_tw", "停班停課")[:1] and "zh_tw" in qsql.analyzers()
    assert qsql.FORMAT.startswith("qsql-") and qsql.__version__.count(".") == 2


# A load in large transactions, in a process of its own. Prints what the engine counts as
# its memory at the end (its structures and its page pool), what the process has committed
# for itself since before the database was opened once that has settled, the rows, and what
# the process held at the moment the load ended.
AFTER_A_LOAD = r"""
import ctypes, random, sys, time
from ctypes import wintypes
import qsql

class Counters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [(n, ctypes.c_size_t) for n in (
        "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
        "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage", "PagefileUsage", "PeakPagefileUsage")]

k32 = ctypes.WinDLL("kernel32")
k32.GetCurrentProcess.restype = ctypes.c_void_p
k32.K32GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.POINTER(Counters), wintypes.DWORD]

def private():
    c = Counters()
    c.cb = ctypes.sizeof(c)
    k32.K32GetProcessMemoryInfo(k32.GetCurrentProcess(), ctypes.byref(c), c.cb)
    return c.PagefileUsage

ROWS, DIM, AT_ONCE = 10000, 1024, 2500
r = random.Random(1)
words = "颱風 停班 停課 公告 所得稅 申報 期限 捷運 路線 半導體 製程 憲法 修正 棒球 聯盟 地震 規模 鐵路 車站 大學 入學 選舉 投票 疫苗 接種 氣候 變遷 河川 汙染 銀行 利率".split()
vectors = [[r.uniform(-1, 1) for _ in range(DIM)] for _ in range(64)]
before = private()
db = qsql.connect(sys.argv[1], memory_budget="64M")
db.execute(f"CREATE TABLE p (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR({DIM}))")
db.execute("CREATE RETRIEVAL INDEX p_ri ON p (body) VECTOR emb")
for first in range(0, ROWS, AT_ONCE):
    db.executemany("INSERT INTO p VALUES (?, ?, ?)", [(i, "".join(r.choices(words, k=60)), vectors[i % 64]) for i in range(first, first + AT_ONCE)])
at_once = private() - before
storage = db.status()["storage"]
engine = storage["resident_bytes"] + storage["pool_pages"] * 16384
until = time.monotonic() + 10
while (held := private() - before) - engine > int(sys.argv[2]) and time.monotonic() < until:
    time.sleep(0.1)
print(engine, held, db.execute("SELECT count(*) FROM p").scalar(), at_once)
"""


@pytest.mark.skipif(sys.platform != "win32", reason="what the allocators of other systems keep after a load has not been measured")
def test_a_process_holds_what_the_engine_counts_after_a_load(tmp_path):
    # The engine frees what a large commit took as soon as it is done, and under a budget of
    # 64 MiB it counts some 54 here at the end. The process holds more at that moment (some
    # 150 MiB, in most runs): the heaps of Windows keep what was freed, and give it back by
    # themselves within a second, whether the process then rests or works. After that the
    # process holds what the engine counts and some 11 MiB (the interpreter's own, and the
    # holes between the pool's pages). A figure read right after a load says the first.
    over = 40 << 20
    child = subprocess.run([sys.executable, "-X", "utf8", "-c", AFTER_A_LOAD, str(tmp_path / "load.qsql"), str(over)], capture_output=True, text=True, encoding="utf-8", timeout=600)
    assert child.returncode == 0, child.stderr
    engine, held, rows, _at_once = map(int, child.stdout.split())
    assert rows == 10000
    assert engine <= 64 << 20, f"the engine counts {engine >> 20} MiB under a budget of 64"
    assert held - engine <= over, f"the process holds {held >> 20} MiB ten seconds after the load, the engine counts {engine >> 20}"


def test_executemany_shows_its_rows_to_whoever_looks(tmp_path):
    """The rows are run some hundred at a time; a generator that reads the database, or
    another connection of the thread, finds what was run for the rows before."""
    with qsql.connect(tmp_path / "a.qsql") as db, qsql.connect(tmp_path / "a.qsql") as other:
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, e VECTOR(2))")

        def rows():
            for i in range(1200):
                if i == 777:
                    assert db.execute("SELECT count(*) FROM t").scalar() == 777
                if i == 1100:
                    assert other.execute("SELECT max(id) FROM t").scalar() == 1099
                yield (i, i % 7, [i, 1.5])

        assert db.executemany("INSERT INTO t VALUES (?, ?, ?)", rows()) == 1200
        assert not db.in_transaction
        assert db.executemany("UPDATE t SET n = :n WHERE id = :id", [{"id": i, "n": -1} for i in range(1150, 1250)]) == 50
        with pytest.raises(qsql.IntegrityError):
            db.executemany("INSERT INTO t (id) VALUES (?)", ((i,) for i in range(2000, 900, -1)))
        assert db.execute("SELECT count(*), sum(n < 0) FROM t").first() == (1200, 50)
        with pytest.raises(qsql.IntegrityError), db.transaction():
            db.executemany("INSERT INTO t (id) VALUES (?)", [(5000,), (5001,)])
            with pytest.raises(qsql.IntegrityError):
                db.executemany("INSERT INTO t (id) VALUES (?)", [(i,) for i in range(6000, 6700)] + [(1,)])
            # inside a transaction of the caller the rows before the one that failed are there
            assert db.execute("SELECT count(*) FROM t WHERE id >= 5000").scalar() == 702
            db.execute("INSERT INTO t (id) VALUES (1)")
        assert db.execute("SELECT count(*) FROM t").scalar() == 1200


def test_backup(tmp_path):
    with qsql.connect(tmp_path / "a.qsql") as db:
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT); CREATE RETRIEVAL INDEX i ON t (body)")
        db.execute("INSERT INTO t VALUES (1, 'a red apple'), (2, 'a green pear')")
        copy = tmp_path / "copy.qsql"
        assert db.backup(copy) == copy.stat().st_size
        with pytest.raises(qsql.StorageError):
            db.backup(copy)
        db.execute("DELETE FROM t")
    with qsql.connect(copy) as db:
        db.check()
        assert db.execute("SELECT id FROM retrieve(i, text => 'pear')").rows == [(2,)]

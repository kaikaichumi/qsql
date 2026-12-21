"""The qsql command (qsql.cli), run as a process: what goes in and what comes out are bytes,
as a script or a terminal sees them.

    pytest engine/crates/qsql-py/tests/test_cli.py
"""

import json
import os
import sqlite3
import subprocess
import sys
import unicodedata
from pathlib import Path

import pytest

import qsql


def run(*args, input=b"", cwd=None):
    """`python -m qsql ARGS` with `input` on standard input: (exit code, stdout, stderr). The
    child has neither PYTHONUTF8 nor PYTHONIOENCODING: what it writes must be UTF-8 because
    the program makes it so, not because of how this test was started."""
    env = {k: v for k, v in os.environ.items() if k not in ("PYTHONUTF8", "PYTHONIOENCODING", "PYTHONLEGACYWINDOWSSTDIO")}
    p = subprocess.run([sys.executable, "-m", "qsql", *map(str, args)], input=input, capture_output=True, cwd=cwd, env=env, timeout=120)
    return p.returncode, p.stdout, p.stderr


def width(text):
    return sum(0 if unicodedata.combining(c) else 2 if unicodedata.east_asian_width(c) in "WF" else 1 for c in text)


@pytest.fixture
def db(tmp_path):
    """A file with a table of awkward values."""
    path = tmp_path / "shop.qsql"
    with qsql.connect(path) as c:
        c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, v VECTOR(5), j JSON, b BLOB, r REAL, ok BOOLEAN)")
        c.execute(
            "INSERT INTO t VALUES (?, ?, ?, ?, ?, ?, ?), (?, ?, ?, ?, ?, ?, ?)",
            [1, '中文名字, 有"引號"', [0.1, 0.2, 0.3, 0.4, 0.5], '{"k": [1, "二"]}', b"\x00\xff", 1.5, True, 2, "amy", None, None, None, None, None],
        )
    return path


# ---- statements in, rows out ----


def test_sql_from_arguments_and_the_exit_code(db):
    code, out, err = run(db, "SELECT id, name FROM t ORDER BY id", "SELECT count(*) FROM t")
    assert (code, err) == (0, b"")
    assert out == '1|中文名字, 有"引號"\n2|amy\n2\n'.encode("utf-8")
    # a statement that fails: the message on stderr, the next statement still runs, exit 1
    code, out, err = run(db, "SELECT nope FROM t", "SELECT 7")
    assert code == 1 and out == b"7\n" and err.startswith(b"Error: ") and b"nope" in err and err.count(b"\n") == 1
    # -bail stops there
    code, out, err = run("-bail", db, "SELECT nope FROM t", "SELECT 7")
    assert code == 1 and out == b"" and b"nope" in err


def test_statements_from_standard_input(db):
    script = "﻿SELECT name\r\n  FROM t -- a comment; with a semicolon\r\n  WHERE id = 1;\r\nSELECT ';' || 'x', 'a''b';\r\n/* nothing */\r\nSELECT 3 AS 中文"
    code, out, err = run(db, input=script.encode("utf-8"))
    assert (code, err) == (0, b"")
    assert out == '中文名字, 有"引號"\n;x|a\'b\n3\n'.encode("utf-8")
    # errors say where they are
    code, out, err = run(db, input=b"SELECT 1;\n\nSELECT nope;\nSELECT 2;\n")
    assert code == 1 and out == b"1\n2\n" and err.startswith(b"Error: standard input:3: ") and b"nope" in err
    # input that is not UTF-8 is refused with a message, not with a traceback
    code, out, err = run(db, input=b"SELECT 'caf\xe9';\n")
    assert code == 1 and err.startswith(b"Error: standard input:1: standard input is not UTF-8")


def test_a_trigger_body_is_one_statement(tmp_path):
    script = b"""CREATE TABLE a (x INTEGER);
CREATE TRIGGER tr AFTER INSERT ON a BEGIN
  INSERT INTO a VALUES (NEW.x + 1);
  SELECT CASE WHEN 1 THEN 2 END;
END;
SELECT 'after';
"""
    code, out, err = run(tmp_path / "t.qsql", input=script)
    # this engine may refuse triggers; either way the body was not cut at its semicolons
    assert out == b"after\n"
    assert err.count(b"Error:") == (0 if code == 0 else 1)


def test_a_prompt_over_a_pipe_shows_a_transcript(db):
    code, out, err = run("-interactive", db, input="SELECT id,\n  名稱\nFROM (SELECT id, name AS 名稱 FROM t)\nWHERE id = 2;\n.mode line\nSELECT 1 AS one;\n".encode("utf-8"))
    assert code == 0 and err == b""
    assert out.decode("utf-8").splitlines() == [
        f"Qsql {qsql.__version__}",
        'Enter ".help" for usage hints.',
        "qsql> SELECT id,",
        "   ...>   名稱",
        "   ...> FROM (SELECT id, name AS 名稱 FROM t)",
        "   ...> WHERE id = 2;",
        "2|amy",
        "qsql> .mode line",
        "qsql> SELECT 1 AS one;",
        "one = 1",
        "qsql> ",
    ]


# ---- how rows are printed ----


def test_every_mode(db):
    sql = "SELECT id, name, v, j, b, r, ok FROM t ORDER BY id"
    out = {m: run(f"-{m}", "-header", db, sql)[1].decode("utf-8") for m in ("list", "csv", "tabs", "json", "line", "markdown", "table", "box")}
    assert out["list"] == 'id|name|v|j|b|r|ok\n1|中文名字, 有"引號"|[0.1, 0.2, 0.3, 0.4, 0.5]|{"k":[1,"二"]}|x\'00ff\'|1.5|true\n2|amy|||||\n'
    assert out["csv"] == 'id,name,v,j,b,r,ok\r\n1,"中文名字, 有""引號""","[0.1, 0.2, 0.3, 0.4, 0.5]","{""k"":[1,""二""]}",x\'00ff\',1.5,true\r\n2,amy,,,,,\r\n'
    assert out["tabs"].splitlines()[1].split("\t")[:2] == ["1", '中文名字, 有"引號"']
    assert json.loads(out["json"]) == [
        {"id": 1, "name": '中文名字, 有"引號"', "v": [0.1, 0.2, 0.3, 0.4, 0.5], "j": {"k": [1, "二"]}, "b": "x'00ff'", "r": 1.5, "ok": True},
        {"id": 2, "name": "amy", "v": None, "j": None, "b": None, "r": None, "ok": None},
    ]
    assert out["line"].splitlines()[:2] == ["  id = 1", 'name = 中文名字, 有"引號"']
    assert out["markdown"].splitlines()[0] == "| id  | name               | v                         | j              | b       | r   | ok   |"
    for mode in ("table", "box", "markdown"):
        lines = out[mode].splitlines()
        # every line as wide as the others on a terminal, Chinese taking two columns
        assert len({width(line) for line in lines}) == 1, (mode, lines)
    # only table and box shorten: a vector to its first numbers and its size
    assert "[0.1, 0.2, 0.3, ... (5)]" in out["table"] and "[0.1, 0.2, 0.3, ... (5)]" in out["box"]
    assert out["table"].splitlines()[3].startswith("|  1 | 中文")  # numbers to the right


def test_long_values_are_shortened_in_table_mode_only(tmp_path):
    path = tmp_path / "long.qsql"
    with qsql.connect(path) as c:
        c.execute("CREATE TABLE d (t TEXT, v VECTOR(384))")
        c.execute("INSERT INTO d VALUES (?, ?)", ["颱風" * 100 + "\n第二行", [0.5] * 384])
    code, out, _ = run("-table", path, "SELECT t, v FROM d")
    lines = out.decode("utf-8").splitlines()
    assert code == 0 and len({width(line) for line in lines}) == 1
    assert "颱風颱風" in lines[3] and "..." in lines[3] and "[0.5, 0.5, 0.5, ... (384)]" in lines[3]
    assert width(lines[3]) < 100
    # .shorten off, and every other mode, give the whole value
    code, out, _ = run("-table", "-cmd", ".shorten off", path, "SELECT t FROM d")
    assert "颱風" * 100 + "\\n第二行" in out.decode("utf-8")
    code, out, _ = run("-list", path, "SELECT t, v FROM d")
    assert out.decode("utf-8") == "颱風" * 100 + "\n第二行|[" + ", ".join(["0.5"] * 384) + "]\n"


# ---- dot commands ----


def test_dot_commands(db, tmp_path):
    script = f""".tables
.headers on
.nullvalue NULL
.separator ;
SELECT id, b FROM t ORDER BY id;
.output {tmp_path / 'out.txt'}
SELECT name FROM t WHERE id = 1;
.output
.once {tmp_path / 'once.csv'}
SELECT 'once';
SELECT 'back';
.print 你好 世界
.mode nope
.frobnicate
.indexes
.exit 4
SELECT 'not reached';
"""
    code, out, err = run(db, input=script.encode("utf-8"))
    assert out.decode("utf-8") == "t\nid;b\n1;x'00ff'\n2;NULL\n'back'\nback\n你好 世界\n"
    assert (tmp_path / "out.txt").read_bytes() == 'name\n中文名字, 有"引號"\n'.encode("utf-8")
    assert (tmp_path / "once.csv").read_text(encoding="utf-8") == "'once'\nonce\n"
    assert code == 4
    assert err.decode("utf-8").splitlines() == ["Error: standard input:13: mode nope is not one of list, csv, tabs, json, line, markdown, table, box", 'Error: standard input:14: unknown command ".frobnicate"; ".help" lists them']
    code, out, err = run(db, ".help")
    assert code == 0 and b".import" in out and b".dump" in out and b".backup" in out


def test_schema_and_indexes(tmp_path):
    from qsql.sqlite_import import capabilities

    path = tmp_path / "s.qsql"
    made = [
        'CREATE TABLE "部門" ("編號" INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE)',
        "CREATE TABLE m (a TEXT, b INTEGER DEFAULT 7, PRIMARY KEY (a, b))",
        "CREATE INDEX m_b ON m (b)",
    ]
    with qsql.connect(path) as c:
        for sql in made:
            c.execute(sql)
        c.execute('CREATE RETRIEVAL INDEX 部門_ri ON "部門" (name)')
    code, out, err = run(path, ".schema", ".schema m", ".indexes", ".tables")
    assert code == 0, err
    lines = out.decode("utf-8").splitlines()
    retrieval = '-- retrieval index "部門_ri" on "部門": its CREATE RETRIEVAL INDEX statement is not shown (this engine does not report it)'
    if capabilities()["sqlite_master"]:
        # the statements as they were written, DEFAULT and all
        schema = [sql + ";" for sql in made] + [retrieval]
        unique = "sqlite_autoindex_部門_1"
    else:
        # made from what the engine says of each table
        schema = [
            'CREATE TABLE "m" ("a" TEXT NOT NULL, "b" INTEGER NOT NULL, PRIMARY KEY ("a", "b"));',
            'CREATE INDEX "m_b" ON "m" ("b");',
            'CREATE TABLE "部門" ("編號" INTEGER PRIMARY KEY, "name" TEXT NOT NULL);',
            'CREATE UNIQUE INDEX "部門_name_key" ON "部門" ("name");',
            retrieval,
        ]
        unique = "部門_name_key"
    assert sorted(lines[: len(schema)]) == sorted(schema)
    rest = lines[len(schema) :]
    of_m = [x for x in schema if x.startswith(("CREATE TABLE m", 'CREATE TABLE "m"', "CREATE INDEX m_b", 'CREATE INDEX "m_b"'))]
    assert rest[: len(of_m)] == of_m and len(of_m) == 2
    assert rest[-4:] == ["m_b", unique, "部門_ri (retrieval index)", "m     部門"]


def test_dump_and_read_give_the_same_database(tmp_path):
    path = tmp_path / "a.qsql"
    values = [
        (1, "it's\n\"quoted\";\t中文", 2**63 - 1, 1e300, b"\x00'\xff", [0.1, -2.5, 1e-7], {"k": "v'"}, True),
        (2, "", -(2**63), float("-inf"), b"", [0.0, 0.0, 0.0], "a JSON string", False),
        (3, None, 0, -0.0, None, None, 5, None),
    ]
    with qsql.connect(path) as c:
        c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, n INTEGER, r REAL, b BLOB, v VECTOR(3), j JSON, f BOOLEAN)")
        c.execute("CREATE TABLE k (a TEXT, b INTEGER, PRIMARY KEY (a, b))")
        c.execute("CREATE TABLE n (x TEXT)")
        c.execute("CREATE INDEX n_x ON n (x)")
        for row in values:
            c.execute("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?, ?, ?)", [json.dumps(v) if i == 6 and v is not None else v for i, v in enumerate(row)])
        c.executemany("INSERT INTO k VALUES (?, ?)", [(f"k{i % 3}", i) for i in range(2500)])
        c.executemany("INSERT INTO n VALUES (?)", [("x",), (None,), ("x",)])
        want = {t: c.execute(f"SELECT * FROM {t} ORDER BY 1, 2").rows for t in ("t", "k")}
        want["n"] = c.execute("SELECT x FROM n ORDER BY rowid").rows
    code, dump, err = run(path, ".dump")
    assert code == 0 and err == b""
    assert dump.startswith(b"-- qsql ") and b"\nCOMMIT;\n" in dump
    (tmp_path / "dump.sql").write_bytes(dump)
    code, out, err = run(tmp_path / "b.qsql", ".read dump.sql", cwd=tmp_path)
    assert (code, out, err) == (0, b"", b"")
    with qsql.connect(tmp_path / "b.qsql") as c:
        got = {t: c.execute(f"SELECT * FROM {t} ORDER BY 1, 2").rows for t in ("t", "k")}
        got["n"] = c.execute("SELECT x FROM n ORDER BY rowid").rows
        assert {r[0]: [ix["name"] for ix in r[4]] for r in c.execute("SELECT tables()")} == {"t": [], "k": [], "n": ["n_x"]}
    assert repr(got) == repr(want)


def test_dump_keeps_what_sqlite_master_holds(tmp_path):
    from qsql.sqlite_import import capabilities

    caps = capabilities()
    if not (caps["sqlite_master"] and caps["view"] and caps["trigger"] and caps["generated"] and caps["foreign_key"] and caps["sequence"] and caps["rowid_insert"]):
        pytest.skip("this engine keeps no schema as written")
    path = tmp_path / "a.qsql"
    with qsql.connect(path) as c:
        c.execute("CREATE TABLE p (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL DEFAULT 'none', at TEXT DEFAULT CURRENT_TIMESTAMP)")
        c.execute("CREATE TABLE k (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id), w INTEGER, area INTEGER GENERATED ALWAYS AS (w * w) STORED)")
        c.execute("CREATE TABLE gaps (x TEXT)")
        c.execute("CREATE VIEW kp AS SELECT k.id, p.name FROM k JOIN p ON p.id = k.pid")
        c.execute("CREATE TABLE log (m TEXT)")
        c.execute("CREATE TRIGGER k_new AFTER INSERT ON k BEGIN INSERT INTO log VALUES ('k ' || NEW.id); END")
        c.execute("INSERT INTO p (name) VALUES ('a'), ('b'), ('c')")
        c.execute("DELETE FROM p WHERE id = 3")
        # the child comes before its parent in the dump (k before p): it must still read back
        c.execute("INSERT INTO k (id, pid, w) VALUES (1, 2, 3)")
        c.execute("INSERT INTO gaps (rowid, x) VALUES (5, 'five'), (9, 'nine')")
    code, dump, err = run(path, ".dump")
    assert code == 0 and err == b""
    (tmp_path / "dump.sql").write_bytes(dump)
    code, out, err = run(tmp_path / "b.qsql", ".read dump.sql", cwd=tmp_path)
    assert (code, out, err) == (0, b"", b"")
    with qsql.connect(tmp_path / "b.qsql") as c:
        assert c.execute("SELECT * FROM kp").rows == [(1, "b")]
        assert c.execute("SELECT area FROM k").scalar() == 9
        # the trigger came after the rows: it fired once in the first file, not again
        assert c.execute("SELECT m FROM log").rows == [("k 1",)]
        assert c.execute("SELECT rowid, x FROM gaps ORDER BY rowid").rows == [(5, "five"), (9, "nine")]
        # AUTOINCREMENT goes on after the deleted 3; the defaults are there
        assert c.execute("INSERT INTO p DEFAULT VALUES RETURNING id, name").rows == [(4, "none")]
        with pytest.raises(qsql.Error):
            c.execute("INSERT INTO k (id, pid, w) VALUES (2, 99, 1)")


def test_schema_and_dump_of_an_engine_without_sqlite_master(tmp_path, monkeypatch, capsys):
    """An engine that keeps no CREATE statements: they are made from what tables() says (in
    this process, with sqlite_master hidden from the shell)."""
    from qsql import cli

    monkeypatch.setattr(cli.Shell, "master", lambda self: None)
    monkeypatch.setattr(cli, "_utf8", lambda: None)
    path = tmp_path / "a.qsql"
    with qsql.connect(path) as c:
        c.execute('CREATE TABLE "部門" ("編號" INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, v VECTOR(2), j JSON)')
        c.execute("CREATE TABLE m (a TEXT, b INTEGER, PRIMARY KEY (a, b))")
        c.execute("CREATE INDEX m_b ON m (b)")
        c.execute("INSERT INTO \"部門\" VALUES (1, '研發', [0.5, 0.25], '\"x\"'), (2, 'it''s', NULL, '{\"k\": [1]}')")
        c.execute("INSERT INTO m VALUES ('x', 1), ('y', 2)")
        unique = [ix["name"] for ix in c.execute("SELECT tables()").rows[1][4] if ix["unique"]][0]
    assert cli.main([str(path), ".schema m"]) == 0
    assert capsys.readouterr().out.splitlines() == ['CREATE TABLE "m" ("a" TEXT NOT NULL, "b" INTEGER NOT NULL, PRIMARY KEY ("a", "b"));', 'CREATE INDEX "m_b" ON "m" ("b");']
    assert cli.main([str(path), ".dump"]) == 0
    dump = capsys.readouterr().out
    name = unique if not unique.startswith("sqlite_") else "部門_name_key"
    assert "DEFAULT values are not in this dump" in dump and f'CREATE UNIQUE INDEX "{name}" ON "部門" ("name");' in dump
    (tmp_path / "dump.sql").write_text(dump, encoding="utf-8")
    assert cli.main([str(tmp_path / "b.qsql"), f".read {tmp_path / 'dump.sql'}", 'SELECT *, typeof(j) FROM "部門" ORDER BY 1', "SELECT * FROM m ORDER BY 1"]) == 0
    assert capsys.readouterr().out.splitlines() == ["1|研發|[0.5, 0.25]|x|json", "2|it's||{\"k\":[1]}|json", "x|1", "y|2"]


def test_import_of_a_csv_file(tmp_path):
    path = tmp_path / "c.qsql"
    (tmp_path / "people.csv").write_bytes("﻿name,age,score,zip\r\n小陳,41,3.5,007\r\n\"Amy, Jr.\",,4,10001\r\nbob,25,1e3,\r\n".encode("utf-8"))
    code, out, err = run(path, ".import people.csv people", "SELECT * FROM people", "SELECT typeof(age), typeof(score), typeof(zip) FROM people LIMIT 1", cwd=tmp_path)
    assert (code, err) == (0, b"")
    assert out.decode("utf-8").splitlines() == ["小陳|41|3.5|007", "Amy, Jr.||4.0|10001", "bob|25|1000.0|", "integer|real|text"]
    # into a table that is there: every row is data (--skip 1 for a header), converted to its column
    with qsql.connect(path) as c:
        c.execute("CREATE TABLE typed (n INTEGER, ok BOOLEAN, t TEXT)")
    (tmp_path / "typed.csv").write_text("n,ok,t\n1,true,x\n2,0,\n", encoding="utf-8")
    code, out, err = run(path, ".import --skip 1 typed.csv typed", "SELECT * FROM typed", cwd=tmp_path)
    assert (code, err) == (0, b"") and out == b"1|true|x\n2|false|\n"
    # a value that does not fit: nothing is imported, and the line is named
    (tmp_path / "bad.csv").write_text("3,true,x\nthree,true,y\n", encoding="utf-8")
    code, out, err = run(path, ".import bad.csv typed", "SELECT count(*) FROM typed", cwd=tmp_path)
    assert code == 1 and out == b"2\n" and err == b"Error: bad.csv:2: 'three' is not an integer; nothing was imported\n"


def test_backup(db, tmp_path):
    code, out, err = run(db, ".backup copy.qsql", "INSERT INTO t (id, name) VALUES (3, 'after')", cwd=tmp_path)
    assert (code, err) == (0, b"")
    with qsql.connect(tmp_path / "copy.qsql") as c:
        assert c.execute("SELECT id, name FROM t ORDER BY id").rows == [(1, '中文名字, 有"引號"'), (2, "amy")]
        c.check()
    code, out, err = run(db, "SELECT count(*) FROM t")
    assert out == b"3\n"


def test_options_and_the_temporary_database(tmp_path):
    code, out, err = run(input=b"SELECT 1 + 1;\n", cwd=tmp_path)
    assert (code, out) == (0, b"2\n") and os.listdir(tmp_path) == []
    code, out, err = run("-version")
    assert out == f"qsql {qsql.__version__}\n".encode()
    code, out, err = run("-nope")
    assert code == 2 and b"unknown option -nope" in err
    code, out, err = run("--csv", "--header", "-cmd", ".nullvalue -", tmp_path / "o.qsql", "SELECT NULL AS a, 'x' AS b")
    assert out == b"a,b\r\n-,x\r\n"
    code, out, err = run("-echo", "-batch", tmp_path / "o.qsql", "SELECT 5")
    assert out == b"SELECT 5\n5\n"
    code, out, err = run(tmp_path / "o.qsql", ".timer on", "SELECT 5")
    assert out == b"5\n" and err.startswith(b"Run Time: real ")


def test_a_sqlite_file_is_not_opened_but_imported(tmp_path):
    con = sqlite3.connect(tmp_path / "old.db")
    con.execute("CREATE TABLE t (x INTEGER)")
    con.close()
    code, out, err = run(tmp_path / "old.db", "SELECT 1")
    assert code == 1 and b"is a SQLite database; bring it over with: qsql import" in err


# ---- qsql import ----


def test_qsql_import(tmp_path):
    con = sqlite3.connect(tmp_path / "old.sqlite")
    con.executescript(
        """CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, meta TEXT, n NUMERIC);
        CREATE VIEW v AS SELECT id FROM notes;
        INSERT INTO notes VALUES (1, '颱風停班', '{"tag": "天氣"}', 1), (2, CAST(x'e5a0b1ff' AS TEXT), '{"tag": "稅"}', 'two');"""
    )
    con.close()
    code, out, err = run("import", "old.sqlite", "new.qsql", "--type", "notes.meta=JSON", "--report", "r.json", cwd=tmp_path)
    assert (code, err) == (0, b""), err
    text = out.decode("utf-8")
    # a text that is not UTF-8 is a BLOB of its bytes in Qsql: not everything is as it was
    assert "old.sqlite -> new.qsql" in text and "notes" in text and "verified" in text and "view v" in text and "not valid UTF-8" in text
    report = json.loads((tmp_path / "r.json").read_text(encoding="utf-8"))
    assert report["tables"][0]["rows"] == 2 and not report["exact"]
    with qsql.connect(tmp_path / "new.qsql") as c:
        assert c.execute("SELECT meta FROM notes WHERE id = 1").scalar() == {"tag": "天氣"}
    # the target is there now: refused, and it is left as it was
    before = (tmp_path / "new.qsql").read_bytes()
    code, out, err = run("import", "old.sqlite", "new.qsql", cwd=tmp_path)
    assert code == 1 and b"exists" in err and (tmp_path / "new.qsql").read_bytes() == before
    # --strict: not everything came over as it was
    code, out, err = run("import", "--strict", "--overwrite", "old.sqlite", "new.qsql", cwd=tmp_path)
    assert code == 3
    code, out, err = run("import", "old.sqlite", cwd=tmp_path)
    assert code == 2 and b"qsql import OLD.sqlite NEW.qsql" in err
    code, out, err = run("import", "--help")
    assert code == 0 and b"--type TABLE.COLUMN=TYPE" in out
    code, out, err = run("import", "nothing.sqlite", "x.qsql", cwd=tmp_path)
    assert code == 1 and b"no such file" in err and not (tmp_path / "x.qsql").exists()


def test_the_command_is_declared_in_the_package():
    pyproject = Path(__file__).resolve().parents[1] / "pyproject.toml"
    if not pyproject.exists():
        pytest.skip("the package's sources are not beside these tests")
    text = pyproject.read_text(encoding="utf-8")
    assert '[project.scripts]\nqsql = "qsql.cli:main"' in text

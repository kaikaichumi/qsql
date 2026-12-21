"""A file of 0.13.0 under what this version added.

    python -X utf8 upgrade.py FIXTURE.qsql DIR

FIXTURE is engine/crates/qsql-core/tests/data/e11_clean.qsql or e11_log.qsql (written by
the engine of v0.13.0: tables `papers` and `notes`, an index on each, two retrieval
indexes); DIR must not exist. Run it with the python.exe of the build under test. It prints
`BAD: []` when:

1. the copy opens, says `older_layouts`, and answers queries 0.13.0 had no words for
   (a join with GROUP BY, a window, a recursive WITH, `sqlite_master`, date functions);
2. it takes what this version added to a schema: a view, a trigger, a foreign key to it,
   ALTER TABLE (a column renamed, one added, one dropped), a partial index, and the
   retrieval indexes go on answering after each;
3. another process opens it beside this one, reads the rows and writes one;
4. `qsql.dbapi2` reads it as `sqlite3` would read a table of those columns;
5. `VACUUM` writes it in the layouts of now (`older_layouts` False), the same answers
   before and after, after a close and an open, and `check()` passes every time.
"""
import shutil
import subprocess
import sys
from pathlib import Path

import qsql
from qsql import dbapi2

OTHER = r"""
import sys, qsql
db = qsql.connect(sys.argv[1], busy_timeout=20)
print(db.execute("SELECT count(*) FROM notes").scalar(), flush=True)
db.execute("INSERT INTO notes (id, cat, body, weight) VALUES (900001, 'other', '另一個行程寫的', 7)")
db.close()
print("done", flush=True)
"""

QUERIES = [
    "SELECT count(*), sum(length(body)), max(length(body)) FROM papers",
    "SELECT cat, count(*), sum(n) FROM notes GROUP BY cat ORDER BY cat",
    "SELECT p.tag, count(*), count(DISTINCT n.cat) FROM papers p JOIN notes n ON n.id = p.id GROUP BY p.tag ORDER BY 1",
    "SELECT id, n, sum(n) OVER (PARTITION BY cat ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM notes WHERE id <= 12 ORDER BY id",
    "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 5) SELECT sum(n) FROM notes WHERE id IN (SELECT i FROM c)",
    "SELECT id, score FROM retrieve(papers_ri, text => '颱風 w17 詞5') LIMIT 4",
    "SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3",
    "SELECT n.id FROM retrieve(notes_ri, text => '颱風 補課') r JOIN notes n ON n.id = r.id WHERE n.n >= 0 ORDER BY r.score DESC, n.id LIMIT 5",
    "SELECT upper(cat) || '-' || printf('%03d', n), date('2024-01-31', '+1 month'), json_object('n', n) FROM notes ORDER BY id LIMIT 3",
]


def answers(db):
    return [db.execute(q).rows for q in QUERIES]


def main():
    fixture, work = Path(sys.argv[1]), Path(sys.argv[2])
    work.mkdir(parents=True)
    path = work / "from_0_13.qsql"
    shutil.copyfile(fixture, path)
    bad = []
    db = qsql.connect(str(path), busy_timeout=20)
    if db.status()["storage"]["older_layouts"] is not True:
        bad.append("the file of 0.13.0 does not say older_layouts")
    first = answers(db)
    if not all(first[:6]) or not first[0][0][0]:
        bad.append(f"a query found nothing: {[len(a) for a in first]}")
    master = db.execute("SELECT type, name FROM sqlite_master ORDER BY 1, 2").rows
    if ("table", "notes") not in master or ("index", "notes_cat") not in master:
        bad.append(f"sqlite_master of the old file: {master}")
    db.check()

    # 2: what this version added to a schema
    notes = db.execute("SELECT count(*) FROM notes").scalar()
    db.execute("CREATE VIEW busy AS SELECT cat, count(*) AS rows FROM notes GROUP BY cat")
    db.execute("CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, note INTEGER REFERENCES notes (id) ON DELETE CASCADE, what TEXT, at TEXT DEFAULT CURRENT_TIMESTAMP)")
    db.execute("CREATE TRIGGER notes_changed AFTER UPDATE OF body ON notes BEGIN INSERT INTO audit (note, what) VALUES (NEW.id, 'body'); END")
    db.execute("CREATE INDEX notes_big ON notes (n) WHERE n > 5")
    changed = db.execute("UPDATE notes SET body = body || ' 補充' WHERE id IN (SELECT id FROM notes ORDER BY id LIMIT 3)").rows[0][0]
    if db.execute("SELECT count(*) FROM audit").scalar() != changed or changed != 3:
        bad.append(f"the trigger wrote {db.execute('SELECT count(*) FROM audit').scalar()} rows for {changed} updates")
    if sum(r[1] for r in db.execute("SELECT * FROM busy").rows) != notes:
        bad.append("the view does not count the table's rows")
    gone = db.execute("SELECT id FROM notes ORDER BY id LIMIT 1").scalar()
    db.execute("DELETE FROM notes WHERE id = ?", (gone,))
    if db.execute("SELECT count(*) FROM audit WHERE note = ?", (gone,)).scalar() != 0:
        bad.append("ON DELETE CASCADE left the rows that referred to a deleted row")
    db.execute("ALTER TABLE notes RENAME COLUMN n TO weight")
    db.execute("ALTER TABLE notes ADD COLUMN seen INTEGER DEFAULT 0")
    db.execute("ALTER TABLE notes ADD COLUMN scratch TEXT")
    db.execute("ALTER TABLE notes DROP COLUMN scratch")
    row = db.execute("SELECT weight, seen FROM notes ORDER BY id LIMIT 1").rows[0]
    if row[1] != 0:
        bad.append(f"a column added to the old table reads {row}")
    if not db.execute("SELECT id FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3").rows:
        bad.append("the retrieval index of the old file finds nothing after ALTER TABLE")
    if "weight" not in db.execute("SELECT sql FROM sqlite_master WHERE name = 'notes'").scalar():
        bad.append("sqlite_master does not show the renamed column")
    db.check()

    # 3: another process beside this one
    out = subprocess.run([sys.executable, "-X", "utf8", "-c", OTHER, str(path)], capture_output=True, text=True, encoding="utf-8", timeout=120).stdout.split()
    if out != [str(notes - 1), "done"]:
        bad.append(f"another process on the old file: {out}")
    if db.execute("SELECT body FROM notes WHERE id = 900001").scalar() != "另一個行程寫的":
        bad.append("the row another process wrote is not there")

    # 4: through the sqlite3 interface (a file takes one kind of connection in a process)
    db.close()
    con = dbapi2.connect(str(path))
    con.row_factory = dbapi2.Row
    r = con.execute("SELECT id, cat, weight FROM notes WHERE id = ?", (900001,)).fetchone()
    if r is None or (r["cat"], r["weight"]) != ("other", 7):
        bad.append(f"dbapi2 reads {None if r is None else tuple(r)}")
    con.close()

    # 5: VACUUM writes it in the layouts of now, and nothing answers otherwise
    db = qsql.connect(str(path), busy_timeout=20)
    QUERIES[:] = [q.replace("sum(n)", "sum(weight)").replace("n.n >= 0", "n.weight >= 0").replace(" n, sum(weight)", " weight, sum(weight)").replace("'%03d', n)", "'%03d', weight)").replace("'n', n)", "'n', weight)") for q in QUERIES]
    before = answers(db)
    size = path.stat().st_size
    freed = db.vacuum()
    if freed != max(0, size - path.stat().st_size):
        bad.append(f"vacuum() says {freed}, the file lost {size - path.stat().st_size}")
    if db.status()["storage"]["older_layouts"] is not False:
        bad.append("older_layouts after VACUUM")
    if answers(db) != before:
        bad.append("answers changed over VACUUM")
    db.check()
    db.close()
    db = qsql.connect(str(path))
    if answers(db) != before or db.status()["storage"]["older_layouts"] is not False:
        bad.append("answers changed after a close and an open")
    if db.vacuum() != 0:
        bad.append("a second VACUUM found something to give back")
    db.check()
    db.close()
    print(f"{fixture.name}: {notes} notes, {size} bytes before VACUUM, {path.stat().st_size} after")
    print("BAD:", bad)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

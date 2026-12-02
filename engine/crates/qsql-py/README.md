# Qsql

An embedded database for AI retrieval: tables, full text (BM25, with Traditional Chinese
analysis) and vectors live in one file and change in one transaction. `retrieve()` in SQL
searches by text, by vector or by both, and every condition on the table applies before the
top k.

```python
import qsql

db = qsql.connect("notes.qsql")
db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept)")
db.executemany("INSERT INTO notes VALUES (?, ?, ?)", [
    (1, "人事", "颱風來襲時停班停課的標準"),
    (2, "財務", "營業稅申報期限與延期的條件"),
])
for id, score in db.execute("SELECT id, score FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5", ("停班停課", "人事")):
    print(id, score)
```

## Install

```
pip install qsql-db
```

The distribution is called `qsql-db` (the name `qsql` on PyPI belongs to another project);
the package you import is `qsql`. One wheel per platform serves CPython 3.9 and later:
Windows x64, Linux x86-64 and arm64 (glibc 2.17+), macOS on Apple silicon and Intel.

## Documentation

In Traditional Chinese, at https://github.com/kaikaichumi/qsql : a five-minute start in the
README, then retrieval, embedding models, the SQL reference, the Python interface, server
mode and operations under `docs/`. Every example there is executed by the project's tests.

## License

Apache-2.0. The licenses of the third-party crates compiled into the wheel are in
`THIRD-PARTY.md` inside it.

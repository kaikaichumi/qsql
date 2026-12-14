"""The memory budget a database gets at the Python surface: none named, each way of writing one, what is refused."""
import os, sys, tempfile
import qsql

d = tempfile.mkdtemp()
p = os.path.join(d, "a.qsql")
has = hasattr(qsql, "default_memory_budget")
print("version", qsql.__version__, "| default_memory_budget():", qsql.default_memory_budget() if has else "no such function")
with qsql.connect(p) as db:
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    db.executemany("INSERT INTO t VALUES (?, ?)", [(i, "颱風" * 40) for i in range(500)])
    print("no budget named ->", db.status()["storage"]["memory_budget"])
for given in ("unlimited", "64MB", " 1.5g ", "268435456", "512M", "4G", "100K", 48 << 20, 0, None):
    try:
        with qsql.connect(p, memory_budget=given) as db:
            print(repr(given), "->", db.status()["storage"]["memory_budget"], "| rows", db.execute("SELECT count(*), sum(length(body)) FROM t").first())
    except Exception as e:
        print(repr(given), "->", type(e).__name__, str(e)[:110])
for bad in ("lots", "2T", "", "1.5", "-1", "1e3", -1, 1.5, True, [1]):
    try:
        qsql.connect(p, memory_budget=bad).close()
        print(repr(bad), "-> ACCEPTED")
    except Exception as e:
        print(repr(bad), "->", type(e).__name__, "(a ValueError too)" if isinstance(e, ValueError) else "", str(e)[:150])
if has:
    a = qsql.connect(p)
    b = qsql.connect(p, memory_budget=qsql.default_memory_budget())
    c = qsql.connect(p, memory_budget=f"{qsql.default_memory_budget()}")
    print("the default, named in bytes and as text: the same open database:", a.raw is b.raw is c.raw)
    for other in ("unlimited", "512M", 1 << 20):
        try:
            qsql.connect(p, memory_budget=other)
            print(repr(other), "-> ACCEPTED beside the default")
        except qsql.InvalidError as e:
            print(repr(other), "beside the default ->", str(e)[str(e).index("is already open"):][:230])
    a.close(); b.close(); c.close()
    u = qsql.connect(p, memory_budget="unlimited")
    try:
        qsql.connect(p)
        print("the default beside unlimited -> ACCEPTED")
    except qsql.InvalidError as e:
        print("the default beside unlimited ->", str(e)[str(e).index("is already open"):][:230])
    u.close()
    # the low-level class is as it was: no budget unless one is given, in bytes
    raw = qsql.Database.open(p)
    print("Database.open without a budget ->", __import__("json").loads(raw.status_json())["storage"]["memory_budget"] if hasattr(raw, "status_json") else raw.status()["storage"]["memory_budget"])

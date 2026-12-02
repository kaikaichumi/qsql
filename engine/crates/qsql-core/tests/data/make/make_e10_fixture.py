"""Write two small databases with the installed qsql 0.10.0 (format qsql-e10/1): documents, a
table and a retrieval index over it whose common terms have runs in blocks; one closed cleanly,
one whose last commits are only in the log."""
import json
import os
import struct
import sys

import qsql

out = sys.argv[1]
mode = sys.argv[2]
assert qsql.__version__ == "0.10.0", qsql.__version__
assert qsql.FORMAT == "qsql-e10/1", qsql.FORMAT


def vec(i):
    x = [((i * 7 + d * 3) % 11) / 11.0 for d in range(8)]
    return struct.pack("<8f", *x)


def body(i):
    if i % 2:
        return f"筆記 第 {i} 則：颱風 假 與 所得稅 申報 的 規定"
    return f"note {i} about typhoon leave and tax filing"


path = os.path.join(out, f"e10_{mode}.qsql")
if os.path.exists(path):
    os.remove(path)
db = qsql.Database.create(path, 8, [("year", "int"), ("source", "text")], "zh_tw", "tenant")
db.begin()
for i in range(30):
    db.put_document(f"doc{i:02}", 1, "t1" if i % 3 else "t2", ["g1"] if i % 2 else ["g2"], json.dumps({"year": 2000 + i, "source": "s%d" % (i % 4)}),
                    [(0, f"颱風 停班停課 公告 {i}", vec(i)), (1, f"所得稅 申報 期限 {i}", vec(i + 100))])
db.set_membership("amy", ["g1"])
db.commit()
db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT, n INTEGER DEFAULT 0)")
db.sql("CREATE INDEX notes_cat ON notes (cat, n)")
db.sql("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (cat)")
for start in range(0, 3000, 300):
    db.sql("BEGIN")
    for i in range(start, start + 300):
        db.sql("INSERT INTO notes VALUES ($1, $2, $3, $4)", [i, f"c{i % 5}", body(i), i % 7])
    db.sql("COMMIT")
db.sql("DELETE FROM notes WHERE id % 10 = 3")
db.sql("UPDATE notes SET body = body || ' 補充說明' WHERE id % 50 = 1")
db.checkpoint()
db.begin()
db.put_document("doc05", 2, "t1", ["g1", "g2"], json.dumps({"year": 2099, "source": "new"}), [(0, "更新 後 的 內容", vec(500))])
db.delete_document("doc06")
db.grant("doc07", "g9")
db.commit()
db.set_fusion_profile(json.dumps({"bias": -0.4, "slope": -5, "pivot": 0.7}))
db.sql("UPDATE notes SET n = 99 WHERE id = 7; DELETE FROM notes WHERE id >= 2980; UPDATE notes SET body = '颱風 過後 的 補課 安排' WHERE id IN (15, 16); INSERT INTO notes VALUES (5000, 'c9', '升級 前 最後 一 筆 颱風', 1)")


def count(sql):
    return json.loads(db.sql(sql))[-1]["rows"][0][0]


facts = {
    "csn": json.loads(db.status_json())["csn"],
    "rows": count("SELECT count(*) FROM notes"),
    "typhoon_c1": count("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE cat = 'c1' LIMIT 5000) x"),
    "typhoon": count("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => '颱風') LIMIT 5000) x"),
    "tax": count("SELECT count(*) FROM (SELECT id FROM retrieve(notes_ri, text => 'tax') LIMIT 5000) x"),
    "top": json.loads(db.sql("SELECT id, score FROM retrieve(notes_ri, text => '颱風 補課 安排') LIMIT 3"))[-1]["rows"],
}
print(os.path.basename(path), json.dumps(facts, ensure_ascii=False), flush=True)
if mode == "log":
    os._exit(0)  # the last commits stay in the log
db.checkpoint()
del db

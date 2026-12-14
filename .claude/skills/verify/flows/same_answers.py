"""The same queries under several budgets: every answer must be the same rows with the same scores.
    python same_answers.py <file> <vectors.npy> <rows> <out.json> <budget or ->"""
import json, sys
import numpy as np
import qsql

path, npy, n, out, mode = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5]
vecs = np.load(npy, mmap_mode="r")
probes = [np.array(vecs[(i * 733 + 5) % n], dtype=np.float32) for i in range(12)]
outside = [np.array(vecs[n + 1000 + i * 31], dtype=np.float32) for i in range(12)]      # vectors that are not in the file
words = ["颱風", "所得稅 申報", "捷運 路線", "半導體 製程", "憲法 條文", "健保 給付", "地震 災害", "大學 入學", "選舉 投票", "鐵路 車站", "颱風 停班 停課", "人工智慧 模型"]
db = qsql.connect(path, **({} if mode == "-" else {"memory_budget": mode}))
res = {"budget": db.status()["storage"]["memory_budget"]}


def rows(sql, params=()):
    return [[round(v, 4) if isinstance(v, float) else v for v in r] for r in db.execute(sql, params).rows]


res["count"] = rows("SELECT count(*), sum(bucket), sum(length(body)) FROM passages")
for i in range(12):
    w, v, o = words[i], probes[i], outside[i]
    res[f"lexical {i}"] = rows("SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?) LIMIT 50", (w,))
    res[f"lexical filtered {i}"] = rows("SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?) WHERE bucket < 10 AND source = 's3' LIMIT 50", (w,))
    res[f"dense {i}"] = rows("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 50", (v,))
    res[f"dense outside {i}"] = rows("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 50", (o,))
    res[f"dense filtered {i}"] = rows("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) WHERE bucket < 5 LIMIT 50", (o,))
    res[f"hybrid {i}"] = rows("SELECT id, score FROM retrieve(p_ri, text => ?, vector => ?) LIMIT 50", (w, o))
    res[f"hybrid rrf {i}"] = rows("SELECT id, score FROM retrieve(p_ri, text => ?, vector => ?, fusion => rrf(60)) WHERE bucket < 50 LIMIT 50", (w, o))
    res[f"join {i}"] = rows("SELECT p.id, p.bucket, length(p.body), r.score FROM retrieve(p_ri, mode => 'lexical', text => ?) r JOIN passages p ON p.id = r.id WHERE p.bucket % 2 = 0 ORDER BY r.score DESC, p.id LIMIT 20", (w,))
    res[f"rows {i}"] = rows("SELECT id, source, bucket, length(body) FROM passages WHERE id BETWEEN ? AND ? ORDER BY id DESC LIMIT 30", (f"p{i * 4001:07d}", f"p{i * 4001 + 300:07d}"))
res["groups"] = rows("SELECT source, count(*), sum(bucket) FROM passages GROUP BY source ORDER BY source")
res["check"] = rows("SELECT check()")
db.close()
json.dump(res, open(out, "w", encoding="utf-8"), ensure_ascii=False)
print(f"budget {res['budget']}: {len(res)} answers written, {sum(len(v) for v in res.values() if isinstance(v, list))} rows")

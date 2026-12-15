"""The tables of the comparison, from runs/bench/results/*.json, as markdown."""

from __future__ import annotations

import json
import os
import platform
from pathlib import Path

from . import NotReady
from .data import FILTER_K, SELECTIVITY

ORDER = ["qsql-default", "qsql-unlimited", "qsql-budget", "sqlite-default", "sqlite-trigram", "sqlite-jieba", "duckdb-default", "duckdb-tuned", "lancedb-default", "lancedb-tuned", "chroma-default"]
NAMES = {
    "qsql-default": "Qsql",
    "qsql-unlimited": "Qsql（不設記憶體上限）",
    # results of 0.13.0, whose default had no budget
    "qsql-budget": "Qsql（記憶體預算 1 GB）",
    "sqlite-default": "SQLite（預設）",
    "sqlite-trigram": "SQLite（trigram）",
    "sqlite-jieba": "SQLite（jieba）",
    "duckdb-default": "DuckDB（預設）",
    "duckdb-tuned": "DuckDB（jieba + HNSW）",
    "lancedb-default": "LanceDB（預設）",
    "lancedb-tuned": "LanceDB（ICU + IVF_PQ）",
    "chroma-default": "Chroma（預設）",
}


def _load(out: Path) -> dict:
    res: dict = {}
    for p in sorted((out / "results").glob("*.json")):
        if p.name.startswith("relational-"):
            continue
        r = json.loads(p.read_text(encoding="utf-8"))
        key = f"{r['system']}-{r['variant']}"
        res.setdefault(key, {})[r["phase"]] = r
    return res


def _mb(b) -> str:
    return "—" if b is None else f"{b / 1e6:,.0f} MB"


# what a run measured as "private", in the words of the report (worker.PRIVATE_IS)
PRIVATE_IS = {"private bytes": "私有位元組，也就是程序自己配置的量", "resident, not of a file": "常駐記憶體裡不屬於任何檔案的頁", "resident": "常駐記憶體"}


def _grew(r: dict, what: str) -> tuple[str, bool]:
    """How far `what` (peak, open, after) lies above the level the phase began at: of the
    private bytes, or of the resident set where a result has no others (one of before
    2026-12-15), and whether it is the latter."""
    if not r.get("ok"):
        return "—", False
    if "base_private" in r:
        return _mb(r[f"{what}_private" if what == "peak" else f"private_{what}"] - r["base_private"]), False
    return _mb(r[f"{what}_rss" if what == "peak" else f"rss_{what}"] - r["base_rss"]) + "＊", True


def _f(x, d=3) -> str:
    return "—" if x is None else f"{x:.{d}f}"


def _ms(x) -> str:
    if x is None:
        return "—"
    return f"{x:.1f}" if x < 100 else f"{x:,.0f}"


def _per_query(raw: Path, relevant: dict) -> dict:
    """{channel: {query: (hit@5, ndcg@10)}} from a worker's raw file (top 10 per question)."""
    import math

    out: dict = {}
    with open(raw, encoding="utf-8") as f:
        for line in f:
            r = json.loads(line)
            rel = relevant[r["q"]]
            hits = [1 if d in rel else 0 for d in r["top10"]]
            ideal = sum(1 / math.log2(i + 2) for i in range(min(10, len(rel))))
            ndcg = sum(h / math.log2(i + 2) for i, h in enumerate(hits)) / ideal if ideal else 0.0
            out.setdefault(r["ch"], {})[r["q"]] = (float(any(hits[:5])), ndcg)
    return out


def _significance(out: Path, keys: list[str], n_boot: int = 2000) -> list[dict]:
    import numpy as np

    qpath = out / "data" / "queries.jsonl"
    base = out / "work" / "raw-qsql-default.jsonl"
    if not qpath.exists() or not base.exists():
        return []
    relevant = {}
    with open(qpath, encoding="utf-8") as f:
        for line in f:
            q = json.loads(line)
            relevant[q["query_id"]] = set(q["relevant"])
    mine = _per_query(base, relevant)
    rng = np.random.default_rng(42)
    rows = []
    for ch in ("lexical", "dense", "hybrid", "hybrid_linear"):
        if ch not in mine:
            continue
        for k in keys:
            if k.startswith("qsql-"):
                continue
            raw = out / "work" / f"raw-{k}.jsonl"
            if not raw.exists():
                continue
            theirs = _per_query(raw, relevant)
            # Qsql's default fusion (linear) against the other system's linear fusion when it
            # has one, else against its only one (RRF)
            other = ch if ch in theirs else ("hybrid" if ch == "hybrid_linear" and "hybrid" in theirs else None)
            if other is None:
                continue
            common = sorted(set(mine[ch]) & set(theirs[other]))
            if not common:
                continue
            row = {"channel": ch, "key": k, "other_channel": other}
            idx = rng.integers(0, len(common), size=(n_boot, len(common)))
            for m, j in (("hit@5", 0), ("ndcg@10", 1)):
                d = np.array([theirs[other][q][j] - mine[ch][q][j] for q in common])
                boot = d[idx].mean(axis=1)
                row[m] = (float(d.mean()), float(np.percentile(boot, 2.5)), float(np.percentile(boot, 97.5)))
            rows.append(row)
    return rows


def write_report(out_dir: str, report: str | None = None) -> Path:
    out = Path(out_dir)
    res = _load(out)
    if not res and not list((out / "results").glob("relational-*.json")):
        raise NotReady(f"{out / 'results'} 裡沒有結果可以整理。先執行：qsql-at bench run --out {out}（或 qsql-at bench relational --out {out}）")
    keys = [k for k in ORDER if k in res] + [k for k in res if k not in ORDER]
    meta = json.loads((out / "data" / "meta.json").read_text(encoding="utf-8")) if (out / "data" / "meta.json").exists() else {}
    L: list[str] = []
    a = L.append
    a("# 和常見方案的比較：量測結果")
    a("")
    a(f"- 機器：{platform.processor() or platform.machine()}，{os.cpu_count()} 個邏輯處理器，{platform.system()} {platform.release()}；Python {platform.python_version()}")
    if meta:
        a(f"- 資料：{meta['passages']:,} 段（{', '.join(f'{k} {v:,}' for k, v in meta['sources'].items())}），{meta['dim']} 維向量（{meta['manifest'].get('model')}，已正規化成單位長度）；"
          f"問題 {meta['queries']:,} 題（dev 分割 {meta['dev_questions_available']:,} 題中分層抽樣），過濾測試用其中前 {meta['filter_queries']} 題")
        a(f"- jieba 斷詞（{meta['jieba']['mode']}）：單一行程約 {meta['jieba']['single_process_seconds_estimate']:.0f} 秒（{meta['corpus_chars']:,} 字）；用 jieba 的設定要另外付這段時間")
    a("")
    a("## 載入、大小、記憶體")
    a("")
    a("| 系統 | 寫入 | 建索引 | 每秒列數 | 檔案大小 | 開檔 | 載入時記憶體（峰值增加） | 查詢時記憶體（開檔後增加／峰值增加） | 查詢時常駐記憶體（峰值增加） |")
    a("|---|---|---|---|---|---|---|---|---|")
    old, measured = False, set()
    for k in keys:
        ld, q = res[k].get("load", {}), res[k].get("query", {})
        if not ld.get("ok"):
            a(f"| {NAMES.get(k, k)} | 失敗：{ld.get('error', '未執行')[:80]} | | | | | | | |")
            continue
        (at_load, o1), (at_open, o2), (at_peak, o3) = _grew(ld, "peak"), _grew(q, "open"), _grew(q, "peak")
        old = old or o1 or o2 or o3
        measured |= {r["private_is"] for r in (ld, q) if r.get("ok") and "private_is" in r}
        resident = _mb(q["peak_rss"] - q["base_rss"]) + ("" if "base_private" in q else "＊") if q.get("ok") else "—"
        a(f"| {NAMES.get(k, k)} | {ld['load_s']:,.0f} 秒 | {ld['finish_s']:,.0f} 秒 | {ld['rows_per_s']:,.0f} | {_mb(ld['bytes'])} | "
          f"{_ms(q.get('open_s', 0) * 1000) + ' ms' if q.get('ok') else '—'} | {at_load} | {at_open}／{at_peak} | {resident} |")
    a("")
    if measured:
        a(f"記憶體是{'、'.join(PRIVATE_IS.get(m, m) for m in sorted(measured))}，比該階段開始時多出來的部分，每 20 ms 取樣一次。"
          "作業系統的檔案快取不在裡面，程序映射的檔案也不在（常駐記憶體那一欄有）。載入時的數字含比較程式手上那一批還沒寫入的列。")
        a("")
    if old:
        a("＊ 2026-12-15 之前量的結果：是常駐記憶體，而且含比較程式自己映射的向量檔（載入時是整個檔，查詢時是核對答案讀到的部分），不是這個系統用的。")
        a("")

    def channel_table(title, chs, cols):
        a(f"## {title}")
        a("")
        a("| 系統 | 通道 | " + " | ".join(c[0] for c in cols) + " |")
        a("|---|---|" + "---|" * len(cols))
        for k in keys:
            q = res[k].get("query", {})
            if not q.get("ok"):
                continue
            for ch in chs:
                r = q["channels"].get(ch)
                if r is None:
                    continue
                a(f"| {NAMES.get(k, k)} | {ch} | " + " | ".join(c[1](r) for c in cols) + " |")
        a("")

    quality = [("Hit@5", lambda r: _f(r["hit@5"])), ("MRR@10", lambda r: _f(r["mrr@10"])), ("nDCG@10", lambda r: _f(r["ndcg@10"])),
               ("Recall@100", lambda r: _f(r["recall@100"])), ("沒有結果的題數", lambda r: f"{r['empty']:,}"), ("p50 ms", lambda r: _ms(r["p50_ms"])),
               ("p95 ms", lambda r: _ms(r["p95_ms"])), ("第一次查詢 ms", lambda r: _ms(r["first_ms"]))]
    channel_table("全文檢索（BM25）", ["lexical"], quality)
    dense = [("Hit@5", lambda r: _f(r["hit@5"])), ("nDCG@10", lambda r: _f(r["ndcg@10"])), ("對精確答案的召回@10", lambda r: _f(r.get("exact_recall@10"))),
             ("召回@10 p5", lambda r: _f(r.get("exact_recall@10_p5"))), ("召回@100", lambda r: _f(r.get("exact_recall@100"))),
             ("p50 ms", lambda r: _ms(r["p50_ms"])), ("p95 ms", lambda r: _ms(r["p95_ms"])), ("第一次查詢 ms", lambda r: _ms(r["first_ms"]))]
    channel_table("向量檢索", ["dense", "dense_approx"], dense)
    channel_table("混合檢索（RRF k=60，兩邊各取前 100）", ["hybrid", "hybrid_linear"], quality)

    a(f"## 帶過濾條件的檢索（k = {FILTER_K}）")
    a("")
    a("向量：和精確答案比（召回 1.0 才算精確）。全文：和同一個系統自己不加條件的排序、只留符合條件的列比（系統自己的排序完整可比時才算「可判定」）。")
    a("「短缺」是符合條件的列夠 k 筆，卻回傳不到 k 筆。")
    a("")
    a("| 系統 | 通道 | " + " | ".join(f"{int(t) / 10:g}%（{res[keys[0]]['query']['filters'][str(t)]['rows'] if keys and res[keys[0]].get('query', {}).get('ok') else '?'} 列）" for t in SELECTIVITY) + " |")
    a("|---|---|" + "---|" * len(SELECTIVITY))
    for k in keys:
        q = res[k].get("query", {})
        if not q.get("ok"):
            continue
        for ch in ("dense", "dense_approx", "lexical"):
            cells = []
            for t in SELECTIVITY:
                f = q["filters"][str(t)].get(ch)
                if f is None:
                    break
                cells.append(f"精確 {f['exact']}/{f['conclusive']}，短缺 {f['shortfall']}，召回 {_f(f['recall_mean'], 2)}，p50 {_ms(f['p50_ms'])} ms"
                             + (f"，違反條件 {f['violations']}" if f["violations"] else "") + (f"，錯誤 {f['errors']}" if f["errors"] else ""))
            if cells:
                a(f"| {NAMES.get(k, k)} | {ch} | " + " | ".join(cells) + " |")
    a("")

    a("## 寫入後立即查詢")
    a("")
    steps = []
    for k in keys:
        for st in res[k].get("fresh", {}).get("steps", []):
            if st["step"] not in steps:
                steps.append(st["step"])
    a("| 步驟 | " + " | ".join(NAMES.get(k, k) for k in keys) + " |")
    a("|---|" + "---|" * len(keys))
    for step in steps:
        cells = []
        for k in keys:
            st = next((x for x in res[k].get("fresh", {}).get("steps", []) if x["step"] == step), None)
            if st is None:
                cells.append("—")
            elif "error" in st:
                cells.append("錯誤")
            else:
                cells.append({True: "✓", False: "✗", None: "—"}[st["ok"]])
        a(f"| {step} | " + " | ".join(cells) + " |")
    a("")

    rel = {p.stem.split("-", 1)[1]: json.loads(p.read_text(encoding="utf-8")) for p in (out / "results").glob("relational-*.json")}
    if rel:
        cols = [s for s in ("qsql", "sqlite", "sqlite-wal") if s in rel]
        a(f"## 關聯式 SQL（訂單 {rel[cols[0]]['orders']:,} 列、客戶 {rel[cols[0]]['customers']:,} 列）")
        a("")
        a("| 操作 | " + " | ".join({"qsql": "Qsql", "sqlite": "SQLite（預設）", "sqlite-wal": "SQLite（WAL）"}[c] for c in cols) + " |")
        a("|---|" + "---|" * len(cols))
        for op in rel[cols[0]]["ops"]:
            a(f"| {op} | " + " | ".join(f"{rel[c]['ops'][op]['ops_per_s']:,.0f}/s（{rel[c]['ops'][op]['ms_per_op']:.3f} ms）" for c in cols) + " |")
        a("| 檔案大小 | " + " | ".join(_mb(rel[c]["bytes"]) for c in cols) + " |")
        a("| 重新開檔加第一個查詢 | " + " | ".join(f"{rel[c]['reopen_first_query_ms']:.1f} ms" for c in cols) + " |")
        a("| 答案和 SQLite 相同 | " + " | ".join("全部相同" if all(rel[c].get("same_answers_as_sqlite", {}).values()) else
                                             "不同：" + ", ".join(x for x, same in rel[c]["same_answers_as_sqlite"].items() if not same) for c in cols) + " |")
        a("")

    sig = _significance(out, keys)
    if sig:
        a("## 差異是否顯著（和 Qsql 逐題成對比較）")
        a("")
        a("差異 = 對照系統 − Qsql，同一批問題逐題相減；95% 信賴區間來自 2,000 次成對 bootstrap。區間不含 0 才算有差異。")
        a("")
        a("| 通道 | 對照系統 | Hit@5 差異 | 95% CI | nDCG@10 差異 | 95% CI |")
        a("|---|---|---|---|---|---|")
        for row in sig:
            a(f"| {row['channel']} | {NAMES.get(row['key'], row['key'])}（{row['other_channel']}） | {row['hit@5'][0]:+.3f} | [{row['hit@5'][1]:+.3f}, {row['hit@5'][2]:+.3f}] | "
              f"{row['ndcg@10'][0]:+.3f} | [{row['ndcg@10'][1]:+.3f}, {row['ndcg@10'][2]:+.3f}] |")
        a("")

    a("## 各系統的設定與版本")
    a("")
    for k in keys:
        q = res[k].get("query") or res[k].get("load") or {}
        info = q.get("info") or {}
        a(f"- **{NAMES.get(k, k)}**：{json.dumps(info.get('versions', {}), ensure_ascii=False)}；{json.dumps(info.get('config', {}), ensure_ascii=False)}")
        for e in (res[k].get("query", {}).get("errors") or [])[:3]:
            a(f"  - 查詢錯誤：{e}")
    a("")
    path = Path(report) if report else out / "report.md"
    path.write_text("\n".join(L), encoding="utf-8")
    return path

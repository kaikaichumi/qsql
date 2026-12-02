#!/usr/bin/env python
"""Convert the 全國法規資料庫 Open API dumps (ChLaw.json = 法律, ChOrder.json = 法規命令)
into qsql-zhtw-eval intermediates.

Mapping
  one 法規 -> one document (doc_id law-<PCode>; title = 法規名稱; text = 前言 (if any) and all
             條文 in order, chapter headings (ArticleType C) kept as lines, each 條 rendered as
             "第 X 條\n<條文內容>", segments joined with a blank line)
  one 條   -> one reference passage (passage_id <doc_id>#<k>, char offsets into the document)
Cap: every 法律 is kept; 法規命令 that are not 廢止 are added in stable-hash order of their
PCode until the total number of passages reaches --max-passages.

Usage:
  python -I convert_law.py --law-json <ChLaw.json> --order-json <ChOrder.json> --out-dir <build/law>
"""
import argparse
import collections
import json
import os
import re
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import detect_script, length_stats, mask_pii, stable_hash, write_jsonl  # noqa: E402

SOURCE = "全國法規資料庫"
LICENSE = "政府資料開放授權條款-第1版 (OGDL-1.0)"
PCODE_RE = re.compile(r"pcode=([A-Za-z0-9]+)", re.I)


def norm_nl(s: str) -> str:
    return s.replace("\r\n", "\n").replace("\r", "\n")


def iso_date(yyyymmdd: str):
    if re.fullmatch(r"\d{8}", yyyymmdd or ""):
        return f"{yyyymmdd[:4]}-{yyyymmdd[4:6]}-{yyyymmdd[6:]}"
    return None


def load(path: str) -> dict:
    with open(path, encoding="utf-8-sig") as f:
        return json.load(f)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--law-json", required=True)
    ap.add_argument("--order-json", required=True)
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--max-passages", type=int, default=150_000)
    ap.add_argument("--include-abolished-orders", action="store_true")
    args = ap.parse_args()
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)

    law = load(args.law_json)
    order = load(args.order_json)

    def n_articles(x):
        return sum(1 for a in x["LawArticles"] if a["ArticleType"] == "A") + (1 if x["LawForeword"].strip() else 0)

    laws = law["Laws"]
    law_articles = sum(n_articles(x) for x in laws)
    budget = args.max_passages - law_articles
    orders_all = order["Laws"]
    orders_pool = [x for x in orders_all if args.include_abolished_orders or x["LawAbandonNote"] != "廢"]
    orders_pool.sort(key=lambda x: stable_hash(PCODE_RE.search(x["LawURL"]).group(1)))
    selected_orders, used = [], 0
    skipped_for_cap = 0
    for x in orders_pool:
        n = n_articles(x)
        if used + n <= budget:
            selected_orders.append(x)
            used += n
        else:
            skipped_for_cap += 1
    selected_orders.sort(key=lambda x: PCODE_RE.search(x["LawURL"]).group(1))

    pii: dict[str, int] = {}
    seen: dict[str, str] = {}
    docs, passages = [], []
    dup = 0
    unknown_types = collections.Counter()
    for dataset, items in (("ChLaw", laws), ("ChOrder", selected_orders)):
        for x in items:
            pcode = PCODE_RE.search(x["LawURL"]).group(1)
            doc_id = f"law-{pcode}"
            segments = []  # (is_passage, text, article_no)
            if x["LawForeword"].strip():
                segments.append((True, "前言\n" + norm_nl(x["LawForeword"]), "前言"))
            for a in x["LawArticles"]:
                content = norm_nl(a["ArticleContent"])
                if a["ArticleType"] == "C":
                    segments.append((False, content.strip(), None))
                elif a["ArticleType"] == "A":
                    no = a["ArticleNo"].strip()
                    segments.append((True, (no + "\n" + content) if no else content, no))
                else:
                    unknown_types[a["ArticleType"]] += 1
                    segments.append((False, content.strip(), None))
            texts = [mask_pii(t, pii) for _, t, _ in segments]
            doc_text = "\n\n".join(texts)
            pos = 0
            k = 0
            for (is_p, _, no), t in zip(segments, texts):
                start, end = pos, pos + len(t)
                assert doc_text[start:end] == t
                if is_p:
                    pid = f"{doc_id}#{k}"
                    k += 1
                    if t in seen:
                        dup += 1
                    else:
                        seen[t] = pid
                        passages.append({
                            "passage_id": pid, "doc_id": doc_id, "start": start, "end": end,
                            "title": x["LawName"], "text": t, "attrs": {"article_no": no},
                        })
                pos = end + 2
            docs.append({
                "doc_id": doc_id, "source": SOURCE, "license": LICENSE, "url": x["LawURL"],
                "title": x["LawName"], "text": doc_text, "script": detect_script(doc_text),
                "lang": "zh-TW", "published_at": iso_date(x["LawModifiedDate"]),
                "attrs": {
                    "法規類別": x["LawCategory"], "法規性質": x["LawLevel"],
                    "最新異動日期": x["LawModifiedDate"], "生效日期": x["LawEffectiveDate"],
                    "廢止註記": x["LawAbandonNote"], "PCode": pcode, "法規網址": x["LawURL"],
                    "英文法規名稱": x["EngLawName"], "dataset": dataset, "n_articles": k,
                },
            })

    write_jsonl(out / "documents.jsonl", docs)
    write_jsonl(out / "passages.jsonl", passages)
    write_jsonl(out / "queries.jsonl", [])
    write_jsonl(out / "qrels.jsonl", [])

    stats = {
        "source": SOURCE,
        "update_date": {"ChLaw": law["UpdateDate"], "ChOrder": order["UpdateDate"]},
        "laws_total": len(laws),
        "laws_abolished_kept": sum(1 for x in laws if x["LawAbandonNote"] == "廢"),
        "law_passages": law_articles,
        "orders_total": len(orders_all),
        "orders_abolished": sum(1 for x in orders_all if x["LawAbandonNote"] == "廢"),
        "orders_eligible": len(orders_pool),
        "orders_selected": len(selected_orders),
        "orders_skipped_for_cap": skipped_for_cap,
        "order_passages_selected": used,
        "order_articles_total_all": sum(n_articles(x) for x in orders_all),
        "max_passages": args.max_passages,
        "documents": len(docs),
        "passages": len(passages),
        "duplicate_passages_dropped": dup,
        "unknown_article_types": dict(unknown_types),
        "pii_masked": pii,
        "passage_chars": length_stats([len(p["text"]) for p in passages]),
        "document_chars": length_stats([len(d["text"]) for d in docs]),
        "script_documents": dict(collections.Counter(d["script"] for d in docs)),
        "documents_by_level": dict(collections.Counter(d["attrs"]["法規性質"] for d in docs)),
    }
    (out / "stats.json").write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(stats, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

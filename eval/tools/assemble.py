#!/usr/bin/env python
"""Merge the per-source intermediates (build/<source>/{documents,passages,queries,qrels}.jsonl)
into the qsql-zhtw-eval layout (spec section 8), write VERSION, BEIR-style qrels TSVs,
MANIFEST.sha256 and a stats.json summary.

Usage:
  python -I assemble.py --build-dir <build> --sources drcd,law,faq --out-dir <qsql-zhtw-eval> --version 0.1-draft
"""
import argparse
import collections
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import length_stats, read_jsonl, sha256_file, write_jsonl  # noqa: E402

DOC_KEYS = ["doc_id", "source", "license", "url", "title", "text", "script", "lang", "published_at", "attrs"]
PASSAGE_KEYS = ["passage_id", "doc_id", "start", "end", "title", "text", "attrs"]
QUERY_KEYS = ["query_id", "text", "bucket", "authoring", "script", "split", "source", "orig_id", "answer", "attrs"]
QREL_KEYS = ["query_id", "doc_id", "passage_id", "start", "end", "grade", "judged_by", "overlap"]


def pick(d: dict, keys) -> dict:
    return {k: d[k] for k in keys if k in d}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--build-dir", required=True)
    ap.add_argument("--sources", default="drcd,law,faq")
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--version", default="0.1-draft")
    args = ap.parse_args()
    build = Path(args.build_dir)
    out = Path(args.out_dir)
    (out / "corpus").mkdir(parents=True, exist_ok=True)
    (out / "queries").mkdir(exist_ok=True)
    (out / "qrels").mkdir(exist_ok=True)

    docs, passages, queries, qrels = [], [], [], []
    per_source = {}
    for src in [s for s in args.sources.split(",") if s]:
        d = build / src
        sd = list(read_jsonl(d / "documents.jsonl"))
        sp = list(read_jsonl(d / "passages.jsonl"))
        sq = list(read_jsonl(d / "queries.jsonl")) if (d / "queries.jsonl").exists() else []
        sr = list(read_jsonl(d / "qrels.jsonl")) if (d / "qrels.jsonl").exists() else []
        docs += sd
        passages += sp
        queries += sq
        qrels += sr
        per_source[src] = {
            "documents": len(sd), "passages": len(sp), "queries": len(sq), "qrels": len(sr),
            "passage_chars": length_stats([len(p["text"]) for p in sp]),
            "document_chars": length_stats([len(x["text"]) for x in sd]),
            "queries_per_split": dict(collections.Counter(q["split"] for q in sq)),
        }

    # integrity checks
    doc_ids = {d["doc_id"] for d in docs}
    assert len(doc_ids) == len(docs), "duplicate doc_id"
    pid = {p["passage_id"] for p in passages}
    assert len(pid) == len(passages), "duplicate passage_id"
    doc_text = {d["doc_id"]: d["text"] for d in docs}
    for p in passages:
        assert p["doc_id"] in doc_text, p["passage_id"]
        assert doc_text[p["doc_id"]][p["start"] : p["end"]] == p["text"], f"offset mismatch {p['passage_id']}"
    qids = {q["query_id"] for q in queries}
    assert len(qids) == len(queries), "duplicate query_id"
    qsplit = {q["query_id"]: q["split"] for q in queries}
    for r in qrels:
        assert r["query_id"] in qsplit and r["doc_id"] in doc_text and r["passage_id"] in pid, r
        assert doc_text[r["doc_id"]][r["start"] : r["end"]], r

    write_jsonl(out / "corpus" / "documents.jsonl", (pick(d, DOC_KEYS) for d in docs))
    write_jsonl(out / "corpus" / "passages.ref.jsonl", (pick(p, PASSAGE_KEYS) for p in passages))
    write_jsonl(out / "queries" / "queries.jsonl", (pick(q, QUERY_KEYS) for q in queries))
    write_jsonl(out / "qrels" / "spans.jsonl", (pick(r, QREL_KEYS) for r in qrels))

    # BEIR-compatible qrels at reference-passage level, one file per split
    by_split = collections.defaultdict(list)
    for r in qrels:
        by_split[qsplit[r["query_id"]]].append(r)
    for split in ("dev", "test", "train"):
        rows = by_split.get(split, [])
        with open(out / "qrels" / f"{split}.tsv", "w", encoding="utf-8", newline="\n") as f:
            f.write("query-id\tcorpus-id\tscore\n")
            for r in rows:
                f.write(f"{r['query_id']}\t{r['passage_id']}\t{r['grade']}\n")

    (out / "VERSION").write_text(args.version + "\n", encoding="utf-8")

    ov = [r["overlap"] for r in qrels]
    stats = {
        "version": args.version,
        "per_source": per_source,
        "total": {
            "documents": len(docs), "passages": len(passages), "queries": len(queries), "qrels": len(qrels),
            "passage_chars": length_stats([len(p["text"]) for p in passages]),
            "queries_per_split": dict(collections.Counter(q["split"] for q in queries)),
            "queries_per_bucket": dict(collections.Counter(q["bucket"] for q in queries)),
            "overlap_buckets": {
                "low<0.3": sum(1 for o in ov if o < 0.3),
                "mid": sum(1 for o in ov if 0.3 <= o < 0.6),
                "high>=0.6": sum(1 for o in ov if o >= 0.6),
            },
            "documents_script": dict(collections.Counter(d["script"] for d in docs)),
        },
    }
    (out / "stats.json").write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(stats, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python
"""Convert DRCD (DRCKnowledgeTeam/DRCD JSON splits) into qsql-zhtw-eval intermediates.

Mapping
  article   -> one document  (doc_id drcd-<article id>; paragraphs of the same article that
               DRCD spread over several splits are merged into one document, in split order
               train, dev, test, then file order)
  paragraph -> one reference passage (passage_id <doc_id>#<k>, char offsets into the document)
  question  -> one query (q-B2-<n>, bucket B2, authoring "reading") with one qrel of grade 3 on
               the whole paragraph; DRCD answers are kept on the query ("answer").
Splits: DRCD training -> train, dev -> dev, test -> test.

Usage:
  python -I convert_drcd.py --raw-dir <raw/drcd> --out-dir <build/drcd>
"""
import argparse
import collections
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import detect_script, length_stats, mask_pii, overlap_score, write_jsonl  # noqa: E402

SPLITS = [("DRCD_training.json", "train"), ("DRCD_dev.json", "dev"), ("DRCD_test.json", "test")]
LICENSE = "CC BY-SA 3.0"
SOURCE_URL = "https://github.com/DRCKnowledgeTeam/DRCD"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw-dir", required=True)
    ap.add_argument("--out-dir", required=True)
    args = ap.parse_args()
    raw = Path(args.raw_dir)
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)

    articles: "collections.OrderedDict[str, dict]" = collections.OrderedDict()
    versions = {}
    title_conflicts = 0
    for fname, split in SPLITS:
        with open(raw / fname, encoding="utf-8") as f:
            data = json.load(f)
        versions[split] = data.get("version")
        for art in data["data"]:
            a = articles.setdefault(art["id"], {"title": art["title"], "paras": [], "splits": []})
            if a["title"] != art["title"]:
                title_conflicts += 1
            if split not in a["splits"]:
                a["splits"].append(split)
            for p in art["paragraphs"]:
                a["paras"].append((split, p))

    pii: dict[str, int] = {}
    seen_text: dict[str, tuple] = {}
    docs, passages, queries, qrels = [], [], [], []
    qn = dup_passages = remapped = shifted = unverified = 0
    per_split = collections.Counter()

    for aid, a in articles.items():
        doc_id = f"drcd-{aid}"
        masked_texts = [mask_pii(p["context"], pii) for _, p in a["paras"]]
        doc_text = "\n\n".join(masked_texts)
        pos = 0
        for k, ((split, p), masked) in enumerate(zip(a["paras"], masked_texts)):
            start, end = pos, pos + len(masked)
            assert doc_text[start:end] == masked
            pid = f"{doc_id}#{k}"
            here = (doc_id, pid, start, end)
            canon = seen_text.get(masked)
            if canon is None:
                seen_text[masked] = here
                passages.append({
                    "passage_id": pid, "doc_id": doc_id, "start": start, "end": end,
                    "title": a["title"], "text": masked,
                    "attrs": {"split": split, "drcd_paragraph_id": p["id"]},
                })
                target = here
            else:
                dup_passages += 1
                target = canon
            for qa in p["qas"]:
                qn += 1
                qid = f"q-B2-{qn:05d}"
                answers = []
                for ans in qa["answers"]:
                    s, t = ans["answer_start"], ans["text"]
                    if masked == p["context"]:
                        ok = p["context"][s : s + len(t)] == t
                    else:  # text changed by PII masking: relocate the answer
                        s2 = masked.find(t)
                        ok = s2 >= 0
                        if ok:
                            s = s2
                            shifted += 1
                    if not ok:
                        unverified += 1
                    answers.append({
                        "text": t, "answer_start": s, "doc_start": target[2] + s,
                        "verified": ok, "drcd_answer_id": ans.get("id"),
                    })
                question = qa["question"]
                queries.append({
                    "query_id": qid, "text": question, "bucket": "B2", "authoring": "reading",
                    "script": detect_script(question), "split": split, "source": "DRCD",
                    "orig_id": qa["id"], "answer": answers,
                })
                if target != here:
                    remapped += 1
                qrels.append({
                    "query_id": qid, "doc_id": target[0], "passage_id": target[1],
                    "start": target[2], "end": target[3], "grade": 3, "judged_by": "dataset",
                    "overlap": overlap_score(question, masked),
                })
                per_split[split] += 1
            pos = end + 2
        docs.append({
            "doc_id": doc_id, "source": "DRCD", "license": LICENSE, "url": SOURCE_URL,
            "title": a["title"], "text": doc_text, "script": detect_script(doc_text),
            "lang": "zh-TW", "published_at": None,
            "attrs": {
                "split": a["splits"][0] if len(a["splits"]) == 1 else "mixed",
                "splits": a["splits"], "drcd_article_id": aid, "drcd_version": versions,
            },
        })

    write_jsonl(out / "documents.jsonl", docs)
    write_jsonl(out / "passages.jsonl", passages)
    write_jsonl(out / "queries.jsonl", queries)
    write_jsonl(out / "qrels.jsonl", qrels)

    ov = [q["overlap"] for q in qrels]
    stats = {
        "source": "DRCD",
        "documents": len(docs),
        "documents_with_paragraphs_in_several_splits": sum(1 for d in docs if len(d["attrs"]["splits"]) > 1),
        "passages": len(passages),
        "duplicate_passages_dropped": dup_passages,
        "queries": len(queries),
        "queries_per_split": dict(per_split),
        "qrels": len(qrels),
        "qrels_remapped_to_canonical_duplicate": remapped,
        "answers_relocated_after_masking": shifted,
        "answers_unverified": unverified,
        "title_conflicts_between_splits": title_conflicts,
        "pii_masked": pii,
        "passage_chars": length_stats([len(p["text"]) for p in passages]),
        "document_chars": length_stats([len(d["text"]) for d in docs]),
        "query_chars": length_stats([len(q["text"]) for q in queries]),
        "overlap_buckets": {
            "low<0.3": sum(1 for o in ov if o < 0.3),
            "mid": sum(1 for o in ov if 0.3 <= o < 0.6),
            "high>=0.6": sum(1 for o in ov if o >= 0.6),
        },
        "script_documents": dict(collections.Counter(d["script"] for d in docs)),
        "script_queries": dict(collections.Counter(q["script"] for q in queries)),
    }
    (out / "stats.json").write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(stats, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

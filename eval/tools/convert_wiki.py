#!/usr/bin/env python
"""Turn the downloaded Cohere wikipedia-2023-11 'zh' parquet shards into
  - a passages JSONL (passage_id "wiki-<_id>", title, text, url)   -> --out-passages
  - a float32 numpy matrix (N, 1024) of the precomputed embeddings  -> --out-npy
  - an ids file, one passage_id per line, aligned with the matrix   -> --out-ids
Rows that contain personal-data patterns (身分證字號 / 09 mobile / e-mail) and exact
duplicate texts are dropped (never masked, so text stays aligned with the embedding).
Also prints a simplified/traditional script-mix estimate.

Usage:
  python -I convert_wiki.py --raw-dir <raw/cohere-wiki-zh> --n 200000 \
     --out-passages <corpus/wiki-zh.passages.jsonl> --out-npy <vectors/x.f32.npy> --out-ids <vectors/x.ids.txt>
"""
import argparse
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import find_pii, length_stats, script_counts  # noqa: E402


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw-dir", required=True)
    ap.add_argument("--n", type=int, default=200_000)
    ap.add_argument("--out-passages", required=True)
    ap.add_argument("--out-npy", required=True)
    ap.add_argument("--out-ids", required=True)
    ap.add_argument("--stats", help="where to write stats json (default: next to passages)")
    args = ap.parse_args()

    import numpy as np
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    raw = Path(args.raw_dir)
    manifest = json.loads((raw / "download.json").read_text(encoding="utf-8"))
    shards = [raw / d["file"] for d in manifest["downloaded"]]

    # ---- pass 1: decide which rows to keep (text columns only) -------------------------
    keep: list[tuple[int, int]] = []  # (shard index, row index within shard)
    rows_out = []
    seen = set()
    dropped_pii = {"email": 0, "id": 0, "mobile": 0, "rows": 0}
    dropped_dup = 0
    mix = {"simp_only": 0, "trad_only": 0, "both": 0, "neither": 0}
    scanned = 0
    for si, shard in enumerate(shards):
        pf = pq.ParquetFile(shard)
        ri = 0
        for batch in pf.iter_batches(batch_size=8192, columns=["_id", "title", "text", "url"]):
            ids = batch.column("_id").to_pylist()
            titles = batch.column("title").to_pylist()
            texts = batch.column("text").to_pylist()
            urls = batch.column("url").to_pylist()
            for _id, title, text, url in zip(ids, titles, texts, urls):
                r = ri
                ri += 1
                if len(keep) >= args.n:
                    continue
                scanned += 1
                p = find_pii(text or "")
                if any(p.values()):
                    dropped_pii["rows"] += 1
                    for k, v in p.items():
                        dropped_pii[k] += v
                    continue
                if text in seen:
                    dropped_dup += 1
                    continue
                seen.add(text)
                s, t = script_counts(text)
                if s and t:
                    mix["both"] += 1
                elif s:
                    mix["simp_only"] += 1
                elif t:
                    mix["trad_only"] += 1
                else:
                    mix["neither"] += 1
                keep.append((si, r))
                rows_out.append({"passage_id": f"wiki-{_id}", "title": title, "text": text, "url": url})
            if len(keep) >= args.n:
                break
        if len(keep) >= args.n:
            break
    n = len(keep)
    print(f"scanned {scanned} rows, keeping {n}; dropped pii rows={dropped_pii['rows']} dups={dropped_dup}", flush=True)

    # ---- pass 2: embeddings ----------------------------------------------------------------
    out_npy = Path(args.out_npy)
    out_npy.parent.mkdir(parents=True, exist_ok=True)
    dim = None
    mm = None
    written = 0
    keep_by_shard: dict[int, set] = {}
    for si, r in keep:
        keep_by_shard.setdefault(si, set()).add(r)
    for si, shard in enumerate(shards):
        if si not in keep_by_shard:
            continue
        wanted = keep_by_shard[si]
        pf = pq.ParquetFile(shard)
        base = 0
        for batch in pf.iter_batches(batch_size=4096, columns=["emb"]):
            col = batch.column("emb")
            lens = pc.list_value_length(col).to_numpy()
            if dim is None:
                dim = int(lens[0])
                mm = np.lib.format.open_memmap(out_npy, mode="w+", dtype=np.float32, shape=(n, dim))
            assert (lens == dim).all(), "embedding dimension is not constant"
            flat = pc.list_flatten(col).to_numpy(zero_copy_only=False).astype(np.float32, copy=False)
            mat = flat.reshape(len(col), dim)
            sel = [i for i in range(len(col)) if (base + i) in wanted]
            if sel:
                mm[written : written + len(sel)] = mat[sel]
                written += len(sel)
            base += len(col)
            if written >= n:
                break
    assert written == n, (written, n)
    mm.flush()
    del mm

    Path(args.out_passages).parent.mkdir(parents=True, exist_ok=True)
    with open(args.out_passages, "w", encoding="utf-8", newline="\n") as f:
        for r in rows_out:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    with open(args.out_ids, "w", encoding="utf-8", newline="\n") as f:
        for r in rows_out:
            f.write(r["passage_id"] + "\n")

    stats = {
        "source": manifest["resolved_repo_id"],
        "revision_sha": manifest["revision_sha"],
        "shards": [d["file"] for d in manifest["downloaded"]],
        "rows_scanned": scanned,
        "rows_kept": n,
        "embedding_dim": dim,
        "dropped_pii": dropped_pii,
        "dropped_exact_duplicates": dropped_dup,
        "script_mix_estimate": mix,
        "passage_chars": length_stats([len(r["text"]) for r in rows_out]),
        "npy": str(out_npy),
        "npy_bytes": os.path.getsize(out_npy),
    }
    stats_path = Path(args.stats) if args.stats else Path(args.out_passages).with_suffix(".stats.json")
    stats_path.write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(stats, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

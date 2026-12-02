#!/usr/bin/env python
"""Download just enough parquet shards of the Cohere Wikipedia-2023-11 embedding
dataset (one language config) to reach a target number of rows.

Only individual files are fetched via huggingface_hub; the whole subset is never
downloaded.  A manifest (download.json) with the resolved repo id, commit sha and
per-file row counts is written next to the files.

Usage:
  uv run --python 3.13 --with huggingface_hub --with pyarrow python -I wiki_download.py \
      --out-dir F:/coding/AI/Qsql/eval/raw/cohere-wiki-zh --config zh --target-rows 200000
"""
import argparse
import datetime as dt
import json
import os
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--repo-id", default="Cohere/wikipedia-2023-11-embed-multilingual-v3")
    ap.add_argument("--config", default="zh")
    ap.add_argument("--target-rows", type=int, default=200_000)
    ap.add_argument("--max-files", type=int, default=6)
    args = ap.parse_args()

    os.environ.setdefault("HF_HUB_DISABLE_PROGRESS_BARS", "1")
    from huggingface_hub import HfApi, hf_hub_download
    import pyarrow.parquet as pq

    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)

    api = HfApi()
    info = api.dataset_info(args.repo_id)
    print(f"repo {args.repo_id} resolved to {info.id} sha={info.sha} lastModified={info.last_modified}", flush=True)
    all_files = api.list_repo_files(args.repo_id, repo_type="dataset", revision=info.sha)
    shard_files = sorted(f for f in all_files if f.startswith(args.config + "/") and f.endswith(".parquet"))
    print(f"{len(shard_files)} parquet shards in config '{args.config}'", flush=True)

    readme = hf_hub_download(args.repo_id, filename="README.md", repo_type="dataset",
                             local_dir=str(out), revision=info.sha)
    print("README ->", readme, flush=True)

    rows = 0
    downloaded = []
    for f in shard_files:
        if rows >= args.target_rows or len(downloaded) >= args.max_files:
            break
        t0 = dt.datetime.now()
        p = hf_hub_download(args.repo_id, filename=f, repo_type="dataset",
                            local_dir=str(out), revision=info.sha)
        n = pq.read_metadata(p).num_rows
        rows += n
        downloaded.append({"file": f, "rows": n, "bytes": os.path.getsize(p)})
        print(f"{f}: {n} rows, {os.path.getsize(p)/1e6:.1f} MB, {(dt.datetime.now()-t0).total_seconds():.0f}s; cumulative rows={rows}", flush=True)

    manifest = {
        "requested_repo_id": args.repo_id,
        "resolved_repo_id": info.id,
        "revision_sha": info.sha,
        "last_modified": str(info.last_modified),
        "config": args.config,
        "shards_in_config": len(shard_files),
        "target_rows": args.target_rows,
        "downloaded": downloaded,
        "cumulative_rows": rows,
        "retrieved_at": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
    }
    (out / "download.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(manifest, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

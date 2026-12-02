#!/usr/bin/env python
"""Fetch metadata and machine-readable files for data.gov.tw FAQ datasets.

For every dataset id the data.gov.tw REST API (api/v2/rest/dataset/<id>) is
queried, the response saved as <out>/<id>/meta.json and each distribution
(CSV/JSON/XML only) downloaded to <out>/<id>/res<k>.<ext>.  A download.json with
URL, size, sha256, content-type and retrieval time is written per dataset.
The master catalogue CSV (dataset 6564) is consulted for the human-readable
授權方式 field.

Usage:
  uv run --python 3.13 --with requests python -I faq_fetch.py \
      --ids 25574,25520 --out-dir F:/coding/AI/Qsql/eval/raw/gov-faq --catalog <datasets.csv>
"""
import argparse
import csv
import datetime as dt
import hashlib
import json
import sys
import time
from pathlib import Path

API = "https://data.gov.tw/api/v2/rest/dataset/{id}"
UA = {"User-Agent": "Mozilla/5.0 (qsql-zhtw-eval corpus builder; contact: see README)"}
ALLOWED = {"CSV": "csv", "JSON": "json", "XML": "xml"}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ids", help="comma separated dataset ids")
    ap.add_argument("--ids-file", help="file with one dataset id per line")
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--catalog", help="data.gov.tw datasets export CSV (for 授權方式 text)")
    ap.add_argument("--sleep", type=float, default=0.6)
    ap.add_argument("--relaxed-x509", action="store_true",
                    help="retry SSL failures with VERIFY_X509_STRICT cleared (chain is still verified); "
                         "needed for several *.gov.tw hosts whose certificates lack a Subject Key Identifier")
    args = ap.parse_args()

    import requests
    import ssl
    from requests.adapters import HTTPAdapter

    class RelaxedAdapter(HTTPAdapter):
        def init_poolmanager(self, *a, **kw):
            ctx = ssl.create_default_context()
            ctx.verify_flags &= ~ssl.VERIFY_X509_STRICT
            kw["ssl_context"] = ctx
            return super().init_poolmanager(*a, **kw)

    strict = requests.Session()
    relaxed = requests.Session()
    relaxed.mount("https://", RelaxedAdapter())

    def fetch(url):
        try:
            return strict.get(url, headers=UA, timeout=120, allow_redirects=True), "strict"
        except requests.exceptions.SSLError:
            if not args.relaxed_x509:
                raise
            return relaxed.get(url, headers=UA, timeout=120, allow_redirects=True), "relaxed-x509"

    ids = []
    if args.ids:
        ids += [x.strip() for x in args.ids.split(",") if x.strip()]
    if args.ids_file:
        ids += [l.strip() for l in open(args.ids_file, encoding="utf-8") if l.strip() and not l.startswith("#")]

    catalog = {}
    if args.catalog:
        csv.field_size_limit(10**9)
        with open(args.catalog, encoding="utf-8-sig", newline="") as f:
            for r in csv.DictReader(f):
                catalog[r.get("資料集識別碼", "")] = r

    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    summary = []
    for did in ids:
        d = out / did
        d.mkdir(exist_ok=True)
        try:
            r = requests.get(API.format(id=did), headers=UA, timeout=60)
            r.raise_for_status()
            meta = r.json()
        except Exception as e:  # noqa: BLE001
            print(f"[{did}] META FAILED: {e}", flush=True)
            summary.append({"id": did, "error": f"meta: {e}"})
            continue
        (d / "meta.json").write_text(json.dumps(meta, ensure_ascii=False, indent=1), encoding="utf-8")
        res = meta.get("result", {})
        cat = catalog.get(did, {})
        rec = {
            "id": did,
            "title": res.get("title"),
            "publisher": cat.get("提供機關") or res.get("publisherOID"),
            "license_code": res.get("license"),
            "license_text": cat.get("授權方式"),
            "dataset_url": f"https://data.gov.tw/dataset/{did}",
            "modifiedDate": res.get("modifiedDate"),
            "publishedDate": res.get("publishedDate"),
            "retrieved_at": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
            "files": [],
        }
        for k, dist in enumerate(res.get("distribution", [])):
            fmt = (dist.get("resourceFormat") or "").upper()
            url = dist.get("resourceDownloadUrl")
            if fmt not in ALLOWED or not url:
                rec["files"].append({"k": k, "format": fmt, "url": url, "skipped": "format not CSV/JSON/XML"})
                continue
            fp = d / f"res{k}.{ALLOWED[fmt]}"
            try:
                time.sleep(args.sleep)
                rr, mode = fetch(url)
                rr.raise_for_status()
                fp.write_bytes(rr.content)
                rec["files"].append({
                    "k": k, "format": fmt, "url": url, "final_url": rr.url, "path": fp.name, "tls": mode,
                    "bytes": len(rr.content), "content_type": rr.headers.get("Content-Type"),
                    "sha256": hashlib.sha256(rr.content).hexdigest(),
                    "declared_encoding": dist.get("resourceCharacterEncoding"),
                    "declared_amount": dist.get("resourceAmount"),
                    "fields": [f.get("name") for f in dist.get("resourceField", [])],
                })
                print(f"[{did}] {rec['title']} | {fmt} {len(rr.content)} B <- {url}", flush=True)
            except Exception as e:  # noqa: BLE001
                rec["files"].append({"k": k, "format": fmt, "url": url, "error": str(e)})
                print(f"[{did}] DOWNLOAD FAILED {url}: {e}", flush=True)
        (d / "download.json").write_text(json.dumps(rec, ensure_ascii=False, indent=1), encoding="utf-8")
        summary.append(rec)
    (out / "fetch_summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=1), encoding="utf-8")
    print(f"done: {len(summary)} datasets -> {out / 'fetch_summary.json'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

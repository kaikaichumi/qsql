#!/usr/bin/env python
"""Write MANIFEST.sha256 for every file under a dataset directory (excluding the manifest
itself), in `<sha256>  <relative posix path>` format, sorted by path. With --check, verify
an existing manifest instead.

Usage:
  python -I manifest.py --dir <qsql-zhtw-eval>
  python -I manifest.py --dir <qsql-zhtw-eval> --check
"""
import argparse
import os
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import sha256_file  # noqa: E402

NAME = "MANIFEST.sha256"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()
    root = Path(args.dir)
    files = sorted(p for p in root.rglob("*") if p.is_file() and p.name != NAME)
    entries = [(sha256_file(p), p.relative_to(root).as_posix()) for p in files]
    if args.check:
        want = {}
        for line in (root / NAME).read_text(encoding="utf-8").splitlines():
            if line.strip():
                h, _, rel = line.partition("  ")
                want[rel] = h
        bad = [(rel, h) for h, rel in entries if want.get(rel) != h]
        missing = [rel for rel in want if rel not in {r for _, r in entries}]
        print(f"checked {len(entries)} files: {len(bad)} mismatched/unlisted, {len(missing)} missing")
        for rel, _ in bad:
            print("  MISMATCH/UNLISTED", rel)
        for rel in missing:
            print("  MISSING", rel)
        return 1 if (bad or missing) else 0
    with open(root / NAME, "w", encoding="utf-8", newline="\n") as f:
        for h, rel in entries:
            f.write(f"{h}  {rel}\n")
    total = sum(p.stat().st_size for p in files)
    print(f"wrote {root / NAME}: {len(entries)} files, {total/1e6:.1f} MB")
    return 0


if __name__ == "__main__":
    sys.exit(main())

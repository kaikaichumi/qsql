#!/usr/bin/env python
"""Convert data.gov.tw FAQ datasets (fetched by faq_fetch.py) into qsql-zhtw-eval intermediates.

Mapping
  one Q/A pair -> one document (doc_id faq-<agency>-<n>, title = question, text = answer)
                  with one passage (the answer), split at paragraph boundaries when the
                  answer is longer than --max-passage-chars
  one question -> one query (q-B1-<n>, bucket B1, authoring "real_question"), grade 3 on the
                  answer passage(s); dev/test split 50/50 by stable hash of the query_id
Only datasets whose licence field is 政府資料開放授權條款-第1版 are used.  Column names are
auto-detected; two irregular layouts (see SPECIAL) have dedicated parsers.  HTML markup inside
answers is stripped; leading enumerators such as "一、Q：" / "A：" are removed; otherwise the
original characters are kept.

Usage:
  python -I convert_faq.py --raw-dir <raw/gov-faq> --out-dir <build/faq>
"""
import argparse
import collections
import csv
import html
import io
import json
import os
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import (detect_script, hash_split, length_stats, mask_pii, overlap_score,  # noqa: E402
                    write_jsonl)

SOURCE = "政府資料開放平臺 FAQ"
LICENSE = "政府資料開放授權條款-第1版 (OGDL-1.0)"
LICENSE_NEEDLE = "政府資料開放授權條款-第1版"

Q_COLS = ["問題", "題目", "問題標題", "問題內容", "問題摘要", "常見問題內容", "常見問題", "存款保險問題",
          "faq_question", "question", "QUESTION", "標題", "次項目", "title", "問", "Q"]
A_COLS = ["解答", "答案", "答案內容", "答案說明", "回答", "回 答", "回應意見", "答覆內容", "答覆", "常見問題答覆",
          "問題解答", "說明資料", "說明", "faq_answer", "answer", "ANSWER", "基金回覆", "內容", "content",
          "description", "答", "A"]
CAT_COLS = ["類別", "分類", "問題分類", "問題類別", "子分類", "常見問題類別", "question_category", "大類", "主類別",
            "次類別", "章節名稱", "問題類型", "問題種類", "單位", "UNITNAME", "DEPTNAME", "機關名稱", "大項目",
            "主分類", "業務名稱", "項目", "class", "category", "發布單位", "Organizer"]
DATE_COLS = ["更新日期", "修正日期", "發布日期", "發佈日期", "公告日期", "建立日期", "日期", "日期時間", "修改時間",
             "建立時間", "更新年度", "資料更新年度", "上版日期", "ModifyDate", "date", "updatedate", "pubDate"]
URL_COLS = ["網址", "來源網址", "相關連結", "Link", "link", "url", "ContentURL"]

AGENCY_SLUG = {
    "財政部北區國稅局": "ntbna", "財政部臺北國稅局": "ntbt", "財政部中區國稅局": "ntbca",
    "財政部南區國稅局": "ntbsa", "財政部高雄國稅局": "ntbk", "財政部國有財產署": "fnp",
    "新北市政府財政局": "ntpc-fin", "臺北市稅捐稽徵處": "tpe-tax", "臺北市政府社會局": "tpe-dosw",
    "臺北市政府捷運工程局": "tpe-dorts", "臺北市政府資訊局": "tpe-doit", "臺北市政府政風處": "tpe-ethics",
    "新北市政府勞工局": "ntpc-labor", "新北市政府捷運工程局": "ntpc-dorts", "新北市政府政風處": "ntpc-ethics",
    "新北市政府農業局": "ntpc-agri", "內政部移民署": "nia", "資訊服務司": "moi-1996", "內政部建築研究所": "abri",
    "金融監督管理委員會": "fsc", "金融監督管理委員會銀行局": "fsc-banking", "金融監督管理委員會保險局": "fsc-insurance",
    "中央存款保險股份有限公司": "cdic", "經濟部智慧財產局": "tipo", "經濟部": "moea",
    "經濟部中小及新創企業署": "sme", "經濟部標準檢驗局": "bsmi", "經濟部水利署": "wra",
    "數位發展部": "moda", "數位發展部數位產業署": "adi", "國家發展委員會": "ndc",
    "國家發展委員會檔案管理局": "archives", "國家科學及技術委員會": "nstc",
    "國家科學及技術委員會新竹科學園區管理局": "sipa", "總統府": "president", "外交部": "mofa",
    "外交部領事事務局": "boca", "國立海洋生物博物館": "nmmba", "台灣糖業股份有限公司": "taisugar",
    "國營臺灣鐵路股份有限公司": "tra", "農業部": "moa", "環境部環境管理署": "moenv",
    "國軍退除役官兵輔導委員會": "vac", "研究發展考核委員會": "tainan-rdec", "數位研考處": "miaoli",
    "法務部法律事務司": "moj-legal", "法務部檢察司": "moj-pros", "法務部國際及兩岸法律司": "moj-intl",
    "法務部會計處": "moj-acct", "法務部保護司": "moj-protect", "法務部行政執行署": "moj-aea",
}

TAG_RE = re.compile(r"</?[A-Za-z][A-Za-z0-9:]*(?:\s[^<>]*)?/?>|<!--.*?-->", re.S)
BR_RE = re.compile(r"<\s*(br|/p|/li|/tr|/div|/h[1-6]|/ol|/ul|/table)\b[^>]*>", re.I)
ENTITY_RE = re.compile(r"&(?:#\d+|#x[0-9a-fA-F]+|[A-Za-z]+);")
ENUM_Q_RE = re.compile(r"^\s*(?:(?:[（(]?[一二三四五六七八九十百]+[、.．)）]|\d{1,3}[、.．)）]|[QqＱ]\d*\s*[:：.．]|問[:：])\s*)+")
ENUM_A_RE = re.compile(r"^\s*(?:(?:[AaＡ]\d*\s*[:：.．]|答[:：])\s*)+")


def clean_text(s: str) -> str:
    if s is None:
        return ""
    s = str(s)
    if TAG_RE.search(s):
        s = BR_RE.sub("\n", s)
        s = TAG_RE.sub("", s)
    if ENTITY_RE.search(s):
        s = html.unescape(s)
    s = s.replace("_x000D_", "")  # Excel CR export artefact seen in some CSVs
    s = s.replace("\r\n", "\n").replace("\r", "\n")
    s = re.sub(r"[ \t　]+\n", "\n", s)
    s = re.sub(r"\n{3,}", "\n\n", s)
    return s.strip()


def clean_question(s: str) -> str:
    s = clean_text(s)
    s2 = ENUM_Q_RE.sub("", s, count=1)
    return s2 if len(s2) >= 4 else s


def clean_answer(s: str) -> str:
    s = clean_text(s)
    s2 = ENUM_A_RE.sub("", s, count=1)
    return s2 if len(s2) >= 5 else s


# ---------------------------------------------------------------------------
# file parsers -> list[dict]
# ---------------------------------------------------------------------------

def decode_bytes(b: bytes) -> str:
    for enc in ("utf-8-sig", "utf-16"):
        try:
            return b.decode(enc)
        except UnicodeDecodeError:
            pass
    for enc in ("cp950", "big5-hkscs"):
        try:
            return b.decode(enc)
        except UnicodeDecodeError:
            pass
    return b.decode("utf-8", errors="replace")


def parse_csv(b: bytes) -> tuple[list[dict], list[str]]:
    text = decode_bytes(b)
    rows = list(csv.reader(io.StringIO(text)))
    rows = [r for r in rows if any(c.strip() for c in r)]
    if not rows:
        return [], []
    header = [h.strip() for h in rows[0]]
    header = [h if h else f"col{i}" for i, h in enumerate(header)]
    out = []
    for r in rows[1:]:
        d = {}
        for i, v in enumerate(r):
            key = header[i] if i < len(header) else f"col{i}"
            d[key] = v
        out.append(d)
    return out, header


def parse_json(b: bytes) -> tuple[list[dict], list[str]]:
    j = json.loads(decode_bytes(b))
    recs = None
    if isinstance(j, list):
        recs = j
    elif isinstance(j, dict):
        for v in j.values():
            if isinstance(v, list) and v and isinstance(v[0], dict):
                recs = v
                break
        if recs is None:
            for v in j.values():
                if isinstance(v, dict):
                    for vv in v.values():
                        if isinstance(vv, list) and vv and isinstance(vv[0], dict):
                            recs = vv
                            break
                if recs is not None:
                    break
    if not recs:
        return [], []
    out = []
    for r in recs:
        if isinstance(r, dict):
            out.append({str(k): (v if isinstance(v, str) else json.dumps(v, ensure_ascii=False) if v is not None else "")
                        for k, v in r.items()})
    header = list(out[0].keys()) if out else []
    return out, header


def _el_text(el) -> str:
    return "".join(el.itertext())


def parse_xml(b: bytes) -> tuple[list[dict], list[str]]:
    root = ET.fromstring(b)
    tag = root.tag.split("}")[-1].lower()
    if tag == "rss":
        out = []
        for item in root.iter("item"):
            d = {}
            for ch in item:
                d[ch.tag.split("}")[-1]] = _el_text(ch)
            out.append(d)
        return out, list(out[0].keys()) if out else []
    # generic: the most frequent repeated element whose children are leaves
    counter = collections.Counter()
    for el in root.iter():
        if len(el) and all(len(ch) == 0 for ch in el):
            counter[el.tag] += 1
    if not counter:
        return [], []
    rec_tag = counter.most_common(1)[0][0]
    out = []
    for el in root.iter(rec_tag):
        out.append({ch.tag.split("}")[-1]: _el_text(ch) for ch in el})
    return out, list(out[0].keys()) if out else []


def parse_file(path: Path, fmt: str):
    b = path.read_bytes()
    if fmt == "CSV":
        return parse_csv(b)
    if fmt == "JSON":
        return parse_json(b)
    if fmt == "XML":
        return parse_xml(b)
    return [], []


# ---------------------------------------------------------------------------
# special layouts
# ---------------------------------------------------------------------------

HEAD1_RE = re.compile(r"^[壹貳參肆伍陸柒捌玖拾]+[\.、．]")
HEAD2_RE = re.compile(r"^[一二三四五六七八九十]+、")
CONTACT_RE = re.compile(r"(小姐|先生)\s*$")


def parse_ntbna_flat(rows: list[dict]) -> list[dict]:
    """財政部北區國稅局 綜合所得稅Q&A (dataset 25574): one physical row per line. A row with a
    numeric 項次 starts a question; a row with empty 項次, a section-style text (壹./一、) and a
    contact name in the third column is a section heading; every other row belongs to the
    current answer (table rows keep their extra cells, tab-separated)."""
    out, cat, cur = [], [], None
    for r in rows:
        vals = list(r.values())
        idx = (vals[0] if len(vals) > 0 else "").strip()
        text = vals[1] if len(vals) > 1 else ""
        contact = (vals[2] if len(vals) > 2 else "").strip()
        t = text.strip()
        if idx:
            if cur:
                out.append(cur)
            cur = {"問題": t, "_lines": [], "類別": " / ".join(cat), "項次": idx}
        elif CONTACT_RE.search(contact) and (HEAD1_RE.match(t) or HEAD2_RE.match(t)) and len(t) <= 80:
            if cur:
                out.append(cur)
                cur = None
            cat = [t] if HEAD1_RE.match(t) else (cat[:1] + [t])
        elif cur is not None:
            cells = [text.rstrip()] + [c.strip() for c in vals[2:] if c.strip()]
            cur["_lines"].append("\t".join(cells))
    if cur:
        out.append(cur)
    for o in out:
        o["解答"] = "\n".join(o.pop("_lines")).strip()
    return out


# datasets whose machine-readable file is unusable (checked by hand)
EXCLUDE = {
    "10547": "malformed CSV export (JSON fragments inside the Source column, 350/352 rows empty)",
}


SPECIAL = {
    "25574": {"parser": parse_ntbna_flat, "q": "問題", "a": "解答", "cat": ["類別"]},
    "14519": {"q": "留言", "a": "基金回覆", "cat": [], "title": "標題", "kind": "message_board", "date": "日期"},
    "11024": {"q": "問題內容", "a": "答覆", "cat": ["問題種類", "單位"], "title": "問題主旨", "kind": "message_board",
              "date": "公告日期"},
    "24756": {"q": "項目", "a": "說明", "cat": [], "extra_a": ["法令依據"]},
    "7301": {"extra_a": ["防治方法"]},     # 病蟲害診斷: 解答 = 診斷, 防治方法 is the actionable part
    "25188": {"extra_a": ["法律依據", "適用對象"]},
}


def detect_columns(header: list[str]):
    """Return (question column candidates in priority order, answer column, category columns,
    date column, url column)."""
    hl = {h.lower(): h for h in header}

    def first(cands):
        for c in cands:
            if c.lower() in hl:
                return hl[c.lower()]
        return None

    a = first(A_COLS)
    qs = [hl[c.lower()] for c in Q_COLS if c.lower() in hl and hl[c.lower()] != a]
    cats = [hl[c.lower()] for c in CAT_COLS if c.lower() in hl and hl[c.lower()] != a and hl[c.lower()] not in qs]
    return qs, a, cats, first(DATE_COLS), first(URL_COLS)


# ---------------------------------------------------------------------------
# passage splitting
# ---------------------------------------------------------------------------

def split_spans(text: str, limit: int) -> list[tuple[int, int]]:
    if len(text) <= limit:
        return [(0, len(text))]
    spans = []
    # paragraph boundaries first
    paras = []
    pos = 0
    for m in re.finditer(r"\n+", text):
        if m.start() > pos:
            paras.append((pos, m.start()))
        pos = m.end()
    if pos < len(text):
        paras.append((pos, len(text)))
    cur_s = cur_e = None
    for s, e in paras:
        if cur_s is None:
            cur_s, cur_e = s, e
        elif e - cur_s <= limit:
            cur_e = e
        else:
            spans.append((cur_s, cur_e))
            cur_s, cur_e = s, e
    if cur_s is not None:
        spans.append((cur_s, cur_e))
    # sentence-level fallback for single oversize paragraphs
    final = []
    for s, e in spans:
        while e - s > limit:
            cut = -1
            for m in re.finditer(r"[。！？；!?;]", text[s : s + limit]):
                cut = m.end()
            if cut < limit // 4:
                cut = limit
            final.append((s, s + cut))
            s = s + cut
            while s < e and text[s] in " 　\n":
                s += 1
        if e > s:
            final.append((s, e))
    return final


# ---------------------------------------------------------------------------

def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw-dir", required=True)
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--max-passage-chars", type=int, default=1500)
    ap.add_argument("--min-question-chars", type=int, default=4)
    ap.add_argument("--min-answer-chars", type=int, default=5)
    args = ap.parse_args()
    raw = Path(args.raw_dir)
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)

    dataset_dirs = sorted((d for d in raw.iterdir() if d.is_dir() and (d / "download.json").exists()),
                          key=lambda d: int(d.name) if d.name.isdigit() else 0)
    pii: dict[str, int] = {}
    seen_answer: dict[str, dict] = {}
    seen_pair: set = set()
    docs, passages, queries, qrels = [], [], [], []
    per_slug_n = collections.Counter()
    qn = 0
    dataset_reports = []
    dup_docs = dup_pairs = 0

    for d in dataset_dirs:
        rec = json.loads((d / "download.json").read_text(encoding="utf-8"))
        did = rec["id"]
        rep = {
            "dataset_id": did, "title": rec.get("title"), "agency": rec.get("publisher"),
            "dataset_url": rec.get("dataset_url"), "license_text": rec.get("license_text"),
            "license_code": rec.get("license_code"), "retrieved_at": rec.get("retrieved_at"),
            "modified_date": rec.get("modifiedDate"), "files": [], "rows_parsed": 0, "qa_pairs": 0,
            "status": "", "columns": None,
        }
        lic_ok = (rec.get("license_text") or "").find(LICENSE_NEEDLE) >= 0 or (
            not rec.get("license_text") and str(rec.get("license_code")) == "1")
        if not lic_ok:
            rep["status"] = f"skipped: licence is not {LICENSE_NEEDLE}"
            dataset_reports.append(rep)
            continue
        if did in EXCLUDE:
            rep["status"] = f"skipped: {EXCLUDE[did]}"
            dataset_reports.append(rep)
            continue
        files = [f for f in rec["files"] if "path" in f]
        if not files:
            rep["status"] = "skipped: no file downloaded"
            dataset_reports.append(rep)
            continue
        # prefer CSV, then JSON, then XML; use every file of the preferred format
        files.sort(key=lambda f: {"CSV": 0, "JSON": 1, "XML": 2}.get(f["format"], 9))
        use = [f for f in files if f["format"] == files[0]["format"]]
        spec = SPECIAL.get(did, {})
        slug = AGENCY_SLUG.get(rec.get("publisher") or "", f"d{did}")
        rows_total = 0
        pairs = 0
        for f in use:
            try:
                rows, header = parse_file(d / f["path"], f["format"])
            except Exception as e:  # noqa: BLE001
                rep["files"].append({"path": f["path"], "url": f.get("url"), "error": str(e)})
                continue
            rows_total += len(rows)
            if "parser" in spec:
                rows = spec["parser"](rows)
                header = list(rows[0].keys()) if rows else header
            qcols, acol, cats, dcol, ucol = detect_columns(header)
            if spec:
                qcols = [spec["q"]] if "q" in spec else qcols
                if spec.get("title"):
                    qcols = qcols + [spec["title"]]
                acol = spec.get("a", acol)
                cats = spec.get("cat", cats)
                dcol = spec.get("date", dcol)
            rep["files"].append({"path": f["path"], "url": f.get("url"), "rows": len(rows), "header": header,
                                 "q_cols": qcols, "a_col": acol, "cat_cols": cats})
            if not qcols or not acol:
                continue
            for i, r in enumerate(rows):
                q = ""
                for qc in qcols:  # first non-empty question-like column
                    q = clean_question(r.get(qc, ""))
                    if len(q) >= args.min_question_chars:
                        break
                a = clean_answer(r.get(acol, ""))
                for extra in spec.get("extra_a", []):  # append labelled supplementary columns
                    v = clean_text(r.get(extra, ""))
                    if v:
                        a = (a + "\n" if a else "") + f"{extra}：{v}"
                if len(q) < args.min_question_chars or len(a) < args.min_answer_chars:
                    continue
                q = mask_pii(q, pii)
                a = mask_pii(a, pii)
                if (q, a) in seen_pair:
                    dup_pairs += 1
                    continue
                seen_pair.add((q, a))
                category = " / ".join(x for x in (clean_text(r.get(c, "")) for c in cats) if x) or None
                attrs = {"agency": rec.get("publisher"), "dataset_id": did, "dataset_title": rec.get("title"),
                         "category": category}
                if dcol and r.get(dcol):
                    attrs["updated"] = clean_text(r.get(dcol))
                if ucol and r.get(ucol):
                    attrs["source_url"] = clean_text(r.get(ucol))
                if spec.get("title") and r.get(spec["title"]):
                    attrs["title"] = clean_text(r.get(spec["title"]))
                if spec.get("kind"):
                    attrs["kind"] = spec["kind"]
                attrs = {k: v for k, v in attrs.items() if v}
                qn += 1
                qid = f"q-B1-{qn:05d}"
                canon = seen_answer.get(a)
                if canon is None:
                    per_slug_n[slug] += 1
                    doc_id = f"faq-{slug}-{per_slug_n[slug]:04d}"
                    spans = split_spans(a, args.max_passage_chars)
                    pids = []
                    for k, (s, e) in enumerate(spans):
                        pid = f"{doc_id}#{k}"
                        passages.append({"passage_id": pid, "doc_id": doc_id, "start": s, "end": e,
                                         "title": q, "text": a[s:e], "attrs": {"agency": rec.get("publisher")}})
                        pids.append((pid, s, e))
                    docs.append({
                        "doc_id": doc_id, "source": SOURCE, "license": LICENSE,
                        "url": attrs.get("source_url") or rec.get("dataset_url"),
                        "title": q, "text": a, "script": detect_script(a), "lang": "zh-TW",
                        "published_at": None, "attrs": attrs,
                    })
                    canon = {"doc_id": doc_id, "pids": pids}
                    seen_answer[a] = canon
                else:
                    dup_docs += 1
                queries.append({
                    "query_id": qid, "text": q, "bucket": "B1", "authoring": "real_question",
                    "script": detect_script(q), "split": hash_split(qid), "source": SOURCE,
                    "orig_id": f"{did}:{i}", "attrs": {"agency": rec.get("publisher"), "dataset_id": did},
                })
                for pid, s, e in canon["pids"]:
                    qrels.append({"query_id": qid, "doc_id": canon["doc_id"], "passage_id": pid, "start": s,
                                  "end": e, "grade": 3, "judged_by": "dataset",
                                  "overlap": overlap_score(q, a[s:e])})
                pairs += 1
        rep["rows_parsed"] = rows_total
        rep["qa_pairs"] = pairs
        rep["status"] = "used" if pairs else "skipped: no question/answer columns detected"
        dataset_reports.append(rep)

    write_jsonl(out / "documents.jsonl", docs)
    write_jsonl(out / "passages.jsonl", passages)
    write_jsonl(out / "queries.jsonl", queries)
    write_jsonl(out / "qrels.jsonl", qrels)
    (out / "datasets.json").write_text(json.dumps(dataset_reports, ensure_ascii=False, indent=1), encoding="utf-8")

    used = [r for r in dataset_reports if r["status"] == "used"]
    ov = [r["overlap"] for r in qrels]
    stats = {
        "source": SOURCE,
        "datasets_seen": len(dataset_reports),
        "datasets_used": len(used),
        "agencies_used": sorted({r["agency"] for r in used}),
        "documents": len(docs),
        "passages": len(passages),
        "documents_split_into_several_passages": sum(1 for d in docs if sum(1 for p in passages if p["doc_id"] == d["doc_id"]) > 1),
        "queries": len(queries),
        "qrels": len(qrels),
        "queries_per_split": dict(collections.Counter(q["split"] for q in queries)),
        "duplicate_answers_remapped": dup_docs,
        "duplicate_qa_pairs_dropped": dup_pairs,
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
        "pairs_per_dataset": {r["dataset_id"]: r["qa_pairs"] for r in used},
        "skipped": {r["dataset_id"]: r["status"] for r in dataset_reports if r["status"] != "used"},
    }
    (out / "stats.json").write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(stats, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

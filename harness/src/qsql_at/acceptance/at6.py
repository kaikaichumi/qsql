"""AT-6 default zh-TW full text (spec §5 AT-6): the Z2 behaviour cases, run on every lexical
analyzer the system offers. The first analyzer is the system's default and decides the status.
Z1 needs the qsql-zhtw-eval set and is not run yet."""

from __future__ import annotations

import numpy as np

from ..checks import Session
from ..corpus import normalize, rng
from ..oracle import Oracle
from ..types import AdapterError, Chunk, Document, Query, Unsupported
from .common import block, check

K = 10
DIM = 8

# (id, category, document text, query): the document must be in the top K
CASES = [
    ("bigram", "兩字詞", "明天放颱風假，學校停課一天", "颱風"),
    ("single_char", "單字", "今年所得稅申報期限延長", "稅"),
    ("tai_variant", "繁簡與兩岸用語", "國立臺灣大學位於臺北市", "台灣"),
    ("cross_strait", "繁簡與兩岸用語", "這套軟體支援雲端同步", "软件"),
    ("li_variant", "異體字", "這裡的風景很美", "這裏"),
    ("li_variant_rev", "異體字", "這裏的風景很美", "這裡"),
    ("zhe_variant", "異體字", "他穿著一件灰色外套", "穿着"),
    ("feng_variant", "異體字", "玉山主峰海拔將近四千公尺", "主峯"),
    ("fullwidth", "全半形", "產品型號ABC123已經停產", "ＡＢＣ１２３"),
    ("fullwidth_rev", "全半形", "產品型號ＡＢＣ１２３已經停產", "ABC123"),
    ("mixed_latin", "中英混雜", "iPhone15電池續航力測試結果", "iPhone15電池"),
    ("law_article", "識別碼", "依民法第184條規定負損害賠償責任", "第184條"),
    ("law_article_spaced", "識別碼", "依民法第 184 條規定負損害賠償責任", "第 184 條"),
    ("stock_code", "識別碼", "台積電股票代號2330今日收盤上漲", "2330"),
    ("model_number", "識別碼", "新款顯示卡RTX 4090效能測試", "RTX 4090"),
    ("code_snake", "程式碼", "呼叫 snake_case_name 函式取得結果", "snake_case_name"),
    ("code_snake_cjk", "程式碼", "呼叫snake_case_name函式取得結果", "snake_case_name"),
    ("code_dotted", "程式碼", "使用 pandas.merge 合併兩個資料表", "pandas.merge"),
]

DISTRACTORS = [
    "今天天氣晴朗，適合到河濱公園散步。",
    "這份報告整理了第三季的營收與毛利。",
    "捷運新路線預計明年年底通車。",
    "請在週五下班前繳交出差申請表。",
    "圖書館延長開放時間到晚上十點。",
    "研究團隊在期刊上發表了實驗結果。",
    "高鐵票價將於下個月起調整。",
    "社區活動中心舉辦親子手作課程。",
    "新版手機應用程式改善了登入流程。",
    "夜市的攤商開始提供行動支付。",
    "醫院門診時間在連假期間暫停。",
    "颶風造成美國東岸大規模停電。",
]

EMPTY_TEXT = "！？。…（）"


def _docs(r) -> list[Document]:
    texts = [(f"z_{cid}", text) for cid, _, text, _ in CASES]
    texts += [(f"x{i:03d}", t) for i, t in enumerate(DISTRACTORS)]
    texts.append(("z_empty", EMPTY_TEXT))
    vecs = normalize(r.standard_normal((len(texts), DIM)))
    return [Document(doc_id, 1, "t0", ["g:all"], {}, [Chunk(0, text, vecs[i])]) for i, (doc_id, text) in enumerate(texts)]


def _run_variant(ctx, variant: str) -> dict:
    remote = ctx.adapter("AT-6", suffix=variant, dim=DIM, attr_schema={}, lexical_analyzer=variant)
    try:
        oracle = Oracle(DIM, {})
        sess = Session(remote, oracle, ctx.violations, "AT-6")
        sess.bulk_load(_docs(rng(ctx.seed, "at6")))
        cases = []
        results = sess.search_batch([Query("lexical", K, text=q) for _, _, _, q in CASES])
        for (cid, category, _, q), res in zip(CASES, results):
            ranks = [i for i, h in enumerate(res.hits) if h.doc_id == f"z_{cid}"]
            cases.append({"id": cid, "category": category, "query": q, "found": bool(ranks),
                          "rank": ranks[0] + 1 if ranks else None, "hits": len(res.hits)})
        try:
            warnings = remote.analyzer_warnings()
            empty = check("pass" if warnings.get("empty_token_fields", 0) >= 1 else "fail", warnings=warnings)
        except Unsupported:
            empty = check("unsupported", reason="分析結果為空時沒有警告，也沒有計數")
    finally:
        remote.close()
    return {"variant": variant, "cases": cases, "passed": sum(c["found"] for c in cases), "total": len(cases), "empty_tokens": empty}


def run(ctx) -> dict:
    probe = ctx.adapter("AT-6", suffix="probe", dim=DIM, attr_schema={})
    try:
        variants = probe.analyzer_variants()
        try:
            probe.probe_analyzer("qsql_no_such_analyzer")
            bad_config = check("fail", reason="指定不存在的分析器時沒有報錯")
        except AdapterError as e:
            bad_config = check("pass", error=str(e).splitlines()[0])
        except Unsupported:
            bad_config = check("unsupported", reason="無法指定分析器")
    finally:
        probe.close()
    if not variants:
        return block({"Z1": check("not_run", reason="需要 qsql-zhtw-eval 評測集"), "Z2": check("unsupported", reason="沒有全文檢索")})

    per_variant = [_run_variant(ctx, v) for v in variants]
    default = per_variant[0]
    failed = [c["id"] for c in default["cases"] if not c["found"]]
    if failed or bad_config["status"] == "fail" or default["empty_tokens"]["status"] == "fail":
        z2_status = "fail"
    elif "unsupported" in (bad_config["status"], default["empty_tokens"]["status"]):
        z2_status = "partial"
    else:
        z2_status = "pass"
    checks = {
        "Z1": check("not_run", reason="需要 qsql-zhtw-eval 評測集"),
        "Z2": check(z2_status, analyzer=default["variant"], passed=default["passed"], total=default["total"],
                    failed_cases=failed, bad_analyzer=bad_config, empty_tokens=default["empty_tokens"]),
    }
    return block(checks, violations=ctx.violations.get("AT-6"), metrics={"variants": per_variant},
                 notes=["Z2 要求 100% 通過；預設分析器之外的結果僅供參考。"])

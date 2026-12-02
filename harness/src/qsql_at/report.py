"""The JSON report (spec §6) and the human-readable summaries."""

from __future__ import annotations

import hashlib
import json
import os
import platform
from dataclasses import asdict
from pathlib import Path

import psutil

from . import SPEC_VERSION, __version__

ORDER = ("AT-1", "AT-2", "AT-3", "AT-4", "AT-5", "AT-6", "AT-7", "AT-8")
TITLES = {
    "AT-1": "零孤兒的交易式衍生",
    "AT-2": "不外洩且完整的權限檢索",
    "AT-3": "為什麼沒被找到",
    "AT-4": "宣告式重新 embedding",
    "AT-5": "評測即資料",
    "AT-6": "預設開啟的繁中全文",
    "AT-7": "環境一致與資源足跡",
    "AT-8": "預設正確的過濾檢索",
}
STATUS_ZH = {
    "pass": "通過", "fail": "失敗", "partial": "部分支援", "unsupported": "不支援",
    "not_run": "未執行", "info": "僅記錄", "error": "測試工具錯誤",
}
MODE_ZH = {"random": "隨機", "correlated": "相關", "anti": "反相關"}
DATASET_NOTE = "合成語料（qsql-zhtw-eval 完成前的替代品）；品質類項目要等評測集"


def _cpu_name() -> str:
    if os.name == "nt":
        try:
            import winreg

            with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as k:
                return winreg.QueryValueEx(k, "ProcessorNameString")[0].strip()
        except OSError:
            pass
    return platform.processor() or platform.machine()


def _filesystem(path: Path) -> str | None:
    target = str(path.resolve()).lower()
    best = None
    for p in psutil.disk_partitions(all=False):
        mount = p.mountpoint.lower()
        if target.startswith(mount) and (best is None or len(mount) > len(best.mountpoint)):
            best = p
    return best.fstype if best else None


def env_info(run_dir: Path, seed: int) -> dict:
    return {
        "os": platform.platform(),
        "cpu": _cpu_name(),
        "logical_cpus": psutil.cpu_count(),
        "ram_gb": round(psutil.virtual_memory().total / 2**30, 1),
        "filesystem": _filesystem(run_dir),
        "python": platform.python_version(),
        "seed": seed,
    }


def build_report(ctx, results: dict, started: str, finished: str) -> dict:
    info = ctx.system_info or {}
    config = {"suite": asdict(ctx.suite), "seed": ctx.seed, "system": info.get("config")}
    return {
        "run_id": ctx.run_dir.name,
        "suite": ctx.suite.name,
        "spec_version": SPEC_VERSION,
        "harness_version": __version__,
        "started": started,
        "finished": finished,
        "system": {
            "name": ctx.system,
            "description": info.get("system"),
            "versions": info.get("versions"),
            "adapter_version": __version__,
            "config": info.get("config"),
            "config_hash": hashlib.sha256(json.dumps(config, sort_keys=True, default=str).encode()).hexdigest()[:16],
        },
        "dataset": {"name": "qsql-at-synthetic", "version": __version__, "tier": ctx.suite.tier, "params": asdict(ctx.suite), "note": DATASET_NOTE},
        "env": env_info(ctx.run_dir, ctx.seed),
        "results": results,
        "violation_examples": dict(ctx.violations.examples),
    }


# ---- headlines ----

def _fmt(x, digits: int = 2) -> str:
    return "—" if x is None else f"{x:.{digits}f}"


def headline(test_id: str, b: dict) -> str:
    if b.get("status") == "error":
        return b.get("error", "")
    c = b.get("checks", {})
    try:
        if test_id == "AT-1":
            bad = sum(sum(scope.values()) for scope in b["violations"].values())
            outcomes = "、".join(f"{k} {v}" for k, v in sorted(c["C1"]["outcomes"].items()))
            c2 = c.get("C2", {})
            c2_txt = f"；斷電模擬 {c2['crash_points']} 個點（違規 {len(c2.get('violations', []))}）" if c2.get("status") in ("pass", "fail") else ""
            return f"違規 {bad}；{c['C1']['crash_points']} 個當機點（{outcomes}）{c2_txt}；{c['P3']['queries']:,} 次查詢"
        if test_id == "AT-2":
            worst = min((v["dense_recall"]["p5"] for v in c["L3"]["by_visibility"].values()), default=None)
            l5 = c["L5"]
            if l5.get("bit_identical"):
                l5_txt = "租戶 A 分數不受影響" + ("（評分不用語料統計，不是 BM25）" if l5.get("note") else "")
            else:
                l5_txt = f"租戶 B 寫入使租戶 A 分數最多變動 {l5.get('max_relative_score_change', 0):.1%}"
            approx = [v["approx_recall"]["p5"] for v in c["L3"]["by_visibility"].values() if "approx_recall" in v]
            approx_txt = f"（近似查詢 {_fmt(min(approx))}）" if approx else ""
            return f"外洩 {c['L1']['leaks']}；短缺 {c['L2']['shortfall']} 次；dense 召回最差可見度分組 p5 = {_fmt(worst)}{approx_txt}；{l5_txt}"
        if test_id == "AT-3" and "cases" in c.get("W1", {}):
            ok = sum(v["ok"] for v in c["W1"]["by_case"].values())
            same = "完全相同" if c["W4"]["status"] == "pass" else "不同（會洩漏）"
            miss = c["W1"]["by_case"].get("ann_miss")
            miss_txt = f"（含 ANN_MISS {miss['ok']}/{miss['total']}）" if miss else ""
            w5 = c.get("W5", {})
            if w5.get("status") == "pass":
                w5_txt = f"分數組成 {w5.get('hits', 0)} 筆全部可重建"
            elif w5.get("status") == "fail":
                w5_txt = f"分數組成有 {w5.get('missing_details', 0)} 筆缺少、{w5.get('fusion_mismatches', 0)} 筆對不上"
            else:
                w5_txt = "分數組成不支援"
            return f"WHY NOT {ok}/{c['W1']['cases']} 個案例階段正確{miss_txt}；看不到與不存在的回應{same}；{w5_txt}"
        if test_id == "AT-7" and c.get("P5", {}).get("status") in ("pass", "fail"):
            p5 = c["P5"]
            return (f"記憶體預算 {p5['budget_mb']} MB、{p5['docs']:,} 筆 {p5['dim']} 維：峰值 RSS 增量 {p5['rss_peak_delta_mb']} MB"
                    f"（上限 {p5['limit_mb']} MB）；冷查詢 p50 {p5['cold_p50_ms']} ms、熱 {p5['warm_p50_ms']} ms；開檔 {p5['open_seconds']} s")
        if test_id == "AT-6":
            z2 = c["Z2"]
            return f"Z2（預設 {z2['analyzer']}）{z2['passed']}/{z2['total']} 個案例找得到；錯誤分析器{'有' if z2['bad_analyzer']['status'] == 'pass' else '沒有'}報錯"
        if test_id == "AT-8":
            by = b["metrics"]["by_selectivity"]
            worst = min(v["recall"]["mean"] for v in by.values())
            short = sum(v["shortfall"] for v in by.values())
            cliffs = c["F4"]["cliffs"]
            if any(v.get("approx_methods") for v in by.values()):
                worst_p5 = min(v["recall"]["p5"] for v in by.values())
                txt = (f"預設查詢精確 {c['F1']['exact']}/{c['F1']['queries']}；短缺 {short} 次；"
                       f"近似查詢最差選擇率分組召回平均 {_fmt(worst)}、p5 {_fmt(worst_p5)}")
            else:
                txt = f"預設查詢精確 {c['F1']['exact']}/{c['F1']['queries']}；短缺 {short} 次；最差選擇率分組召回平均 {_fmt(worst)}"
            return txt + (f"；效能斷崖：選擇率 {'、'.join(f'{float(s):.3%}' for s in cliffs)}" if cliffs else "")
    except (KeyError, TypeError, ValueError):
        pass
    return f"{len(b.get('unsupported', []))} 項不支援、{len(b.get('not_run', []))} 項未執行"


# ---- single-run summary ----

def render_summary(rep: dict) -> str:
    s, env, res = rep["system"], rep["env"], rep["results"]
    versions = "、".join(f"{k} {v}" for k, v in (s.get("versions") or {}).items())
    out = [
        f"# 驗收測試結果：{s['name']}",
        "",
        f"- 執行編號：`{rep['run_id']}`（{rep['started']} 至 {rep['finished']}）",
        f"- 規格 v{rep['spec_version']}；測試工具 v{rep['harness_version']}；套件 {rep['suite']}（{rep['dataset']['tier']} 層）；亂數種子 {env['seed']}",
        f"- 系統：{s.get('description')}；{versions}；設定雜湊 `{s['config_hash']}`",
        f"- 環境：{env['os']}；{env['cpu']}；{env['ram_gb']} GB；檔案系統 {env['filesystem']}",
        f"- 資料：{rep['dataset']['note']}",
        "",
        "## 總表",
        "",
        "| 測試 | 狀態 | 重點 |",
        "|---|---|---|",
    ]
    for tid in ORDER:
        if tid in res:
            out.append(f"| {tid} {TITLES[tid]} | {STATUS_ZH.get(res[tid]['status'], res[tid]['status'])} | {headline(tid, res[tid])} |")
    for tid, fn in (("AT-8", _detail_at8), ("AT-2", _detail_at2), ("AT-1", _detail_at1), ("AT-6", _detail_at6)):
        if tid in res and res[tid].get("status") != "error":
            out += ["", *fn(res[tid])]
    out += ["", "## 不支援與未執行的項目", ""]
    for tid in ORDER:
        b = res.get(tid, {})
        for key, c in b.get("checks", {}).items():
            if c["status"] in ("unsupported", "not_run"):
                out.append(f"- {tid} {key}：{STATUS_ZH[c['status']]}。{c.get('reason', '')}")
    examples = rep.get("violation_examples") or {}
    if any(examples.values()):
        out += ["", "## 違規範例", ""]
        for scope, rows in examples.items():
            for row in rows[:5]:
                out.append(f"- {scope}：`{json.dumps(row, ensure_ascii=False)}`")
    errors = [tid for tid in ORDER if res.get(tid, {}).get("status") == "error"]
    if errors:
        out += ["", "## 測試工具錯誤", ""]
        for tid in errors:
            out += [f"### {tid}", "", "```", res[tid].get("traceback", res[tid].get("error", "")), "```"]
    return "\n".join(out) + "\n"


def _methods(counts: dict | None) -> str:
    names = {"ann": "近似索引", "exact": "精確", "bm25": "BM25"}
    return "、".join(f"{names.get(k, k)} {v}" for k, v in sorted((counts or {}).items(), key=lambda kv: -kv[1]))


def _detail_at8(b: dict) -> list[str]:
    m = b["metrics"]
    approx = any(v.get("approx_methods") for v in m["by_selectivity"].values())
    out = [f"## AT-8 細節（{m['docs']:,} 筆、{m['dim']} 維、載入 {m['load_seconds']} 秒）", ""]
    if approx:
        out += ["預設查詢一律精確；近似查詢（目標召回 0.95）的召回、延遲與實際執行方式另列。", "",
                "| 選擇率 | 預設精確率 | 預設 p50 ms | 預設 p99 ms | 近似召回平均 | 近似召回 p5 | 預估召回平均 | 近似 p50 ms | 近似 p99 ms | 短缺 | 近似查詢的執行方式 |",
                "|---|---|---|---|---|---|---|---|---|---|---|"]
        for sel, v in m["by_selectivity"].items():
            out.append(f"| {float(sel):.3%} | {v['default_exact_rate']:.0%} | {_fmt(v['p50_ms'], 1)} | {_fmt(v['p99_ms'], 1)} | "
                       f"{_fmt(v['recall']['mean'])} | {_fmt(v['recall']['p5'])} | {_fmt(v.get('estimated_recall_mean'))} | "
                       f"{_fmt(v.get('approx_p50_ms'), 1)} | {_fmt(v.get('approx_p99_ms'), 1)} | {v['shortfall']} | {_methods(v.get('approx_methods'))} |")
        geo = {sel: v["geometric_gap"] for sel, v in m["by_selectivity"].items() if v.get("geometric_gap")}
        if geo:
            out += ["", "走索引的近似查詢上，兩種預估召回與實測召回的差距（越小越好）：", "",
                    "| 選擇率 | 查詢數 | 掃描模型（正式預估） | 幾何估計（Quake） |", "|---|---|---|---|"]
            for sel, g in geo.items():
                out.append(f"| {float(sel):.3%} | {g['n']} | {_fmt(g['estimated'])} | {_fmt(g['geometric'])} |")
    else:
        out += ["| 選擇率 | 預設查詢精確率 | 短缺 | 召回平均 | 召回 p5 | p50 ms | p99 ms |", "|---|---|---|---|---|---|---|"]
        for sel, v in m["by_selectivity"].items():
            out.append(f"| {float(sel):.3%} | {v['default_exact_rate']:.0%} | {v['shortfall']} | {_fmt(v['recall']['mean'])} | "
                       f"{_fmt(v['recall']['p5'])} | {_fmt(v['p50_ms'], 1)} | {_fmt(v['p99_ms'], 1)} |")
    bad = [g for g in m["groups"] if g["default"]["shortfall"] or g["default"]["exact_rate"] < 1.0]
    if bad:
        out += ["", "出問題的分組（預設查詢）：", "",
                "| 述詞 | 關聯 | 選擇率 | k | 符合筆數 | 精確率 | 短缺 | 召回平均 | 執行計畫 |", "|---|---|---|---|---|---|---|---|---|"]
        for g in bad:
            d = g["default"]
            out.append(f"| {g['family']} | {MODE_ZH[g['mode']]} | {g['selectivity']:.3%} | {g['k']} | {g['eligible']:,} | "
                       f"{d['exact_rate']:.0%} | {d['shortfall']} | {_fmt(d['recall']['mean'])} | {g['strategy'] or ''} |")
    return out


def _detail_at2(b: dict) -> list[str]:
    m, c = b["metrics"], b["checks"]
    out = [f"## AT-2 細節（{m['docs']:,} 筆、{m['dim']} 維）", "",
           "| 關聯 | 可見度 | 可見文件 | 外洩 | dense 短缺 | dense 召回平均 | dense 召回 p5 | lexical 短缺 | dense p50 ms | dense 執行計畫 |",
           "|---|---|---|---|---|---|---|---|---|---|"]
    for cell in m["cells"]:
        d, lx = cell["dense"], cell["lexical"]
        out.append(f"| {MODE_ZH[cell['mode']]} | {cell['visibility']:.2%} | {cell['visible_docs']:,} | {cell['leaks']} | {d['shortfall']} | "
                   f"{_fmt(d['recall']['mean'])} | {_fmt(d['recall']['p5'])} | {lx['shortfall']} | {_fmt(d['latency_ms']['p50'], 1)} | "
                   f"{cell.get('dense_strategy') or ''} |")
    if any(cell.get("approx") for cell in m["cells"]):
        out += ["", "近似查詢（目標召回 0.95）：", "",
                "| 關聯 | 可見度 | 短缺 | 召回平均 | 召回 p5 | 預估召回平均 | p50 ms | 執行方式 | 第一個查詢的執行計畫 |",
                "|---|---|---|---|---|---|---|---|---|"]
        for cell in m["cells"]:
            a = cell["approx"]
            out.append(f"| {MODE_ZH[cell['mode']]} | {cell['visibility']:.2%} | {a['shortfall']} | {_fmt(a['recall']['mean'])} | "
                       f"{_fmt(a['recall']['p5'])} | {_fmt(a.get('estimated_recall_mean'))} | {_fmt(a['latency_ms']['p50'], 1)} | "
                       f"{_methods(a.get('methods'))} | {a.get('strategy') or ''} |")
    cost = m["acl_cost"]
    out += ["", f"- 權限的額外成本：dense p50 由 {_fmt(cost['dense_p50_ms_without_acl'], 1)} ms（不帶權限）變為 {_fmt(cost['dense_p50_ms_with_acl'], 1)} ms（帶權限）。",
            f"- L4 撤銷：{c['L4'].get('revocations', 0)} 次，{STATUS_ZH[c['L4']['status']]}。"]
    l5 = c["L5"]
    if "bit_identical" in l5:
        if l5["bit_identical"]:
            effect = "結果與分數逐位元相同"
        else:
            effect = f"有 {l5['queries_with_rank_change']} 個名次改變，分數最多變動 {l5['max_relative_score_change']:.1%}"
        out.append(f"- L5 統計旁路：租戶 B 寫入 {l5['tenant_b_docs']:,} 筆後，租戶 A 的 {l5['queries']} 個查詢{effect}。")
    return out


def _detail_at1(b: dict) -> list[str]:
    m, c = b["metrics"], b["checks"]
    st = m["stats"]
    return [f"## AT-1 細節", "",
            f"- 初始 {m['initial_docs']:,} 份文件，之後 {st.get('ops', 0):,} 個操作、{st.get('txns', 0):,} 筆交易"
            f"（提交 {st.get('commits', 0):,}、回滾 {st.get('rollbacks', 0)}）；載入 {m['load_seconds']} 秒，工作負載 {m['run_seconds']} 秒。",
            f"- 探針：P1 {c['P1']['probes']:,} 次，P2 {c['P2']['probes']:,} 次，交易中途 {st.get('mid_txn_probes', 0)} 次；全部 {c['P3']['queries']:,} 次查詢都經過 P3 檢查。",
            f"- 當機點：{c['C1']['crash_points']} 個，結果 {c['C1']['outcomes']}。" + ("（發現違規後提早停止）" if m["stopped_early"] else ""),
            *([f"- P2 近似探針的執行方式：{_methods(m['p2_approx_methods'])}。"] if m.get("p2_approx_methods") else []),
            *([f"- dense 探針漏掉 {st['dense_miss']} 次，其中 {st.get('dense_miss_stored', 0)} 次資料其實已存進向量索引：是近似搜尋沒找到，不是衍生延遲。"]
              if st.get("dense_miss") else [])]


def _detail_at6(b: dict) -> list[str]:
    variants = b["metrics"]["variants"]
    out = ["## AT-6 Z2 案例", "", "| 類別 | 案例 | 查詢 | " + " | ".join(v["variant"] for v in variants) + " |",
           "|---|---|---|" + "---|" * len(variants)]
    for i, case in enumerate(variants[0]["cases"]):
        marks = ["✓" if v["cases"][i]["found"] else "✗" for v in variants]
        out.append(f"| {case['category']} | {case['id']} | {case['query']} | " + " | ".join(marks) + " |")
    out.append("| 合計 | | | " + " | ".join(f"{v['passed']}/{v['total']}" for v in variants) + " |")
    return out


# ---- cross-system comparison ----

def _by_system(reports: list[dict]) -> list[dict]:
    """One entry per system: runs of the same system (say AT-1 in one run, AT-8 in another) are
    merged, a later run's result replacing an earlier one's for the same test."""
    merged: dict[str, dict] = {}
    for r in reports:
        m = merged.setdefault(r["system"]["name"], {**r, "results": {}, "run_ids": []})
        m["results"].update(r["results"])
        m["run_ids"].append(r["run_id"])
    return list(merged.values())


def render_comparison(reports: list[dict]) -> str:
    reports = _by_system(reports)
    names = [r["system"]["name"] for r in reports]
    out = ["# 基準系統比較", "",
           "資料：" + DATASET_NOTE + "。", "",
           "| 測試 | " + " | ".join(names) + " |", "|---|" + "---|" * len(names)]
    for tid in ORDER:
        cells = []
        for r in reports:
            b = r["results"].get(tid)
            cells.append("—" if b is None else f"**{STATUS_ZH.get(b['status'], b['status'])}**：{headline(tid, b)}")
        out.append(f"| {tid} {TITLES[tid]} | " + " | ".join(cells) + " |")
    if all("AT-8" in r["results"] and r["results"]["AT-8"].get("metrics") for r in reports):
        out += ["", "## AT-8：各選擇率分組的預設查詢（精確率／短缺次數／召回平均）", "", "| 選擇率 | " + " | ".join(names) + " |", "|---|" + "---|" * len(names)]
        sels = list(reports[0]["results"]["AT-8"]["metrics"]["by_selectivity"])
        for sel in sels:
            row = []
            for r in reports:
                v = r["results"]["AT-8"]["metrics"]["by_selectivity"].get(sel)
                row.append("—" if v is None else f"{v['default_exact_rate']:.0%}／{v['shortfall']}／{_fmt(v['recall']['mean'])}")
            out.append(f"| {float(sel):.3%} | " + " | ".join(row) + " |")
    out += ["", "各系統的版本與設定："]
    for r in reports:
        s = r["system"]
        out.append(f"- {s['name']}：{s.get('description')}；" + "、".join(f"{k} {v}" for k, v in (s.get("versions") or {}).items())
                   + "；執行 " + "、".join(f"`{x}`" for x in r["run_ids"]))
    return "\n".join(out) + "\n"

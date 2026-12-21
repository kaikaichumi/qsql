"""Command line: qsql-at run | compare | pg | systems."""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import time
import traceback
from datetime import datetime
from pathlib import Path

from .acceptance import TESTS
from .adapter import SYSTEMS
from .context import SUITES, RunContext, suite_with
from .report import STATUS_ZH, build_report, headline, render_comparison, render_summary


def _now() -> str:
    return datetime.now().astimezone().isoformat(timespec="seconds")


def cmd_run(args) -> int:
    overrides = dict(kv.split("=", 1) for kv in args.set)
    if args.corpus:
        from .realdata import load_manifest

        overrides["corpus"] = str(Path(args.corpus).resolve())
        overrides.setdefault("dim", str(load_manifest(args.corpus)["dim"]))
    suite = suite_with(args.suite, overrides)
    tests = list(TESTS) if args.tests == "all" else [t.strip().upper() for t in args.tests.split(",")]
    unknown = [t for t in tests if t not in TESTS]
    if unknown:
        print(f"未知的測試：{', '.join(unknown)}", file=sys.stderr)
        return 2
    run_dir = Path(args.out) / f"{datetime.now():%Y%m%d-%H%M%S}-{args.system}-{suite.name}"
    run_dir.mkdir(parents=True)
    ctx = RunContext(args.system, suite, args.seed, run_dir)
    print(f"執行 {args.system}，套件 {suite.name}，輸出到 {run_dir}", flush=True)
    results, started = {}, _now()
    for tid in tests:
        print(f"[{tid}] 執行中…", flush=True)
        t0 = time.perf_counter()
        try:
            results[tid] = TESTS[tid](ctx)
        except Exception as e:  # a harness failure is reported, the remaining tests still run
            results[tid] = {"status": "error", "error": f"{type(e).__name__}: {e}".splitlines()[0], "traceback": traceback.format_exc()}
            print(traceback.format_exc(), file=sys.stderr, flush=True)
        results[tid]["seconds"] = round(time.perf_counter() - t0, 1)
        print(f"[{tid}] {STATUS_ZH.get(results[tid]['status'])}（{results[tid]['seconds']} 秒）：{headline(tid, results[tid])}", flush=True)
    ctx.close()
    report = build_report(ctx, results, started, _now())
    (run_dir / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2, default=str), encoding="utf-8")
    (run_dir / "summary.md").write_text(render_summary(report), encoding="utf-8")
    if not args.keep_work:
        shutil.rmtree(run_dir / "work", ignore_errors=True)
    print(f"報告：{run_dir / 'report.json'}\n摘要：{run_dir / 'summary.md'}")
    return 1 if any(r["status"] == "error" for r in results.values()) else 0


def cmd_compare(args) -> int:
    reports = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.reports]
    text = render_comparison(reports)
    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
        print(f"比較表：{args.out}")
    else:
        print(text)
    return 0


def cmd_pg(args) -> int:
    from .pgcluster import PgCluster

    c = PgCluster()
    if args.action == "init":
        c.initdb()
        c.start()
    elif args.action == "start":
        c.start()
    elif args.action == "stop":
        c.stop()
    elif args.action == "restart":
        c.stop()
        c.start()
    print(f"{'執行中' if c.running() else '已停止'}：{c.dsn}（資料目錄 {c.datadir}）")
    return 0


def cmd_funcfuzz(args) -> int:
    from collections import Counter

    from .funcfuzz import known, run as run_funcs

    t0 = time.perf_counter()
    r = run_funcs(args.calls, args.seed)
    seconds = time.perf_counter() - t0
    kinds = [known(m) for m in r.mismatches]
    new = [m for m, k in zip(r.mismatches, kinds) if k is None]
    print(
        f"funcfuzz：{r.calls} 個呼叫，兩邊都拒絕 {r.both_failed} 個，只有 Qsql 拒絕 {sum(r.refused.values())} 個，"
        f"不一致 {len(r.mismatches)} 個（已知的 {len(r.mismatches) - len(new)} 個、新的 {len(new)} 個），{seconds:.1f} 秒"
    )
    if r.refused:
        print("  只有 Qsql 拒絕：" + "、".join(f"{name} {n}" for name, n in r.refused.most_common(10)))
    # the known kinds stay in view: one that no longer comes up was fixed
    for (kind, meant), n in Counter(k for k in kinds if k).most_common():
        print(f"  {'刻意不同' if meant else '已知缺陷'} {n} 個：{kind}")
    for name, sql, q, s in new[:20]:
        print(f"  - {sql}\n    Qsql {q!r}；SQLite {s!r}")
    if args.out:
        report = {
            "calls": r.calls,
            "seed": args.seed,
            "both_failed": r.both_failed,
            "refused": dict(r.refused),
            "refusals": [{"function": name, "error": error, "call": sql, "sqlite": repr(s)} for (name, error), (sql, s) in r.refusals.items()],
            "mismatches": [{"function": m[0], "call": m[1], "qsql": repr(m[2]), "sqlite": repr(m[3]), "known": k[0] if k else None, "meant": bool(k and k[1])} for m, k in zip(r.mismatches, kinds)],
            "seconds": round(seconds, 1),
        }
        Path(args.out).write_text(json.dumps(report, ensure_ascii=False, indent=1), encoding="utf-8")
    return 0 if not new else 1


def cmd_bench(args) -> int:
    from .compare import NotReady

    try:
        return _bench(args)
    except NotReady as e:
        # what was asked for cannot be done as asked: say what to do, without a traceback
        print(f"qsql-at bench {args.bench_cmd}: {e}", file=sys.stderr)
        return 2


def _bench(args) -> int:
    from .compare import NotReady

    if args.bench_cmd == "prepare":
        from .compare.data import prepare

        prepare(args.corpus, args.out, args.queries, args.filter_queries, args.seed)
        return 0
    if args.bench_cmd == "run":
        from .compare.runner import ALL, run as run_bench

        specs = ALL if args.systems == "all" else [s.strip() for s in args.systems.split(",") if s.strip()]
        done = run_bench(args.data, args.out, specs, [p.strip() for p in args.phases.split(",") if p.strip()], keep=args.keep)
        return 0 if all(d["rc"] == 0 for d in done) else 1
    if args.bench_cmd == "relational":
        from .compare.relational import run as run_relational

        if args.rows < 1000:
            raise NotReady(f"--rows 至少是 1000（給的是 {args.rows}）：列數太少時量到的只是雜訊")
        run_relational(args.rows, args.out)
        return 0
    from .compare.render import write_report

    path = write_report(args.out, args.report)
    print(f"報告：{path}")
    return 0


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except AttributeError:
            pass
    ap = argparse.ArgumentParser(prog="qsql-at", description="Qsql 驗收測試工具（specs/acceptance-tests.md）")
    sub = ap.add_subparsers(dest="cmd", required=True)
    run = sub.add_parser("run", help="對一個系統執行驗收測試")
    run.add_argument("--system", required=True, choices=sorted(SYSTEMS))
    run.add_argument("--suite", default="smoke", choices=list(SUITES))
    run.add_argument("--tests", default="all", help="例如 AT-1,AT-8；預設全部")
    run.add_argument("--seed", type=int, default=42)
    run.add_argument("--out", default="runs")
    run.add_argument("--set", action="append", default=[], metavar="KEY=VALUE", help="覆寫套件參數，例如 n_flat=20000")
    run.add_argument("--corpus", help="真實語料的資料集描述檔（JSON，見 realdata.py）；AT-2 與 AT-8 改用真實段落與問題的向量")
    run.add_argument("--keep-work", action="store_true", help="保留受測資料庫檔案")
    cmp_ = sub.add_parser("compare", help="把多份 report.json 合成比較表")
    cmp_.add_argument("reports", nargs="+")
    cmp_.add_argument("--out")
    pg = sub.add_parser("pg", help="管理專案內的私有 PostgreSQL 叢集")
    pg.add_argument("action", choices=["init", "start", "stop", "restart", "status"])
    ev = sub.add_parser("eval", help="在真實評測集上量 BM25、dense 與 RRF 的檢索品質")
    ev.add_argument("--corpus", required=True, help="資料集描述檔（JSON，見 realdata.py）")
    ev.add_argument("--system", default="qsql", choices=sorted(SYSTEMS))
    ev.add_argument("--split", default="dev", choices=["dev", "test", "train", "all"])
    ev.add_argument("--max-docs", type=int)
    ev.add_argument("--max-queries", type=int)
    ev.add_argument("--seed", type=int, default=42)
    ev.add_argument("--out", default="runs")
    ev.add_argument("--profile", help="融合設定檔（JSON）；安裝後以 calibrated 通道一起評測")
    ev.add_argument("--fit", action="store_true", help="在這個分割上擬合融合設定檔（AT-5 E5），寫到執行目錄的 fusion_profile.json")
    ec = sub.add_parser("eval-compare", help="比較兩次 eval 的兩個通道：逐查詢差異、成對 bootstrap 信賴區間與符號翻轉檢定（AT-5 E4）")
    ec.add_argument("run_a")
    ec.add_argument("run_b")
    ec.add_argument("--a-channel", default="rrf")
    ec.add_argument("--b-channel", default="rrf")
    ec.add_argument("--out", help="寫入 markdown 與 JSON（同名 .json）的路徑")
    ec.add_argument("--seed", type=int, default=42)
    p1 = sub.add_parser("at7-p1", help="AT-7 P1：比較同一個套件在兩種模式（例如 qsql 與 qsql-http）的 report.json，逐項檢查必須一致")
    p1.add_argument("report_a")
    p1.add_argument("report_b")
    p1.add_argument("--out", help="寫入 JSON 的路徑")
    fz = sub.add_parser("sqlfuzz", help="關聯式 SQL 的對照測試：同樣的隨機寫入與查詢同時送進 Qsql 與 SQLite，結果必須一致")
    fz.add_argument("--seeds", type=int, default=20)
    fz.add_argument("--statements", type=int, default=400, help="每個種子的查詢與寫入數")
    fz.add_argument("--first-seed", type=int, default=1)
    fz.add_argument("--keys", type=int, default=0, help="另外以各種型別的值查主鍵與索引（WHERE、join、IN 子查詢）的種子數")
    fz.add_argument("--joins", type=int, default=0, help="另外比對較大資料表之間隨機 join 的種子數")
    fz.add_argument("--out", help="寫入 JSON 報告的路徑")
    ff = sub.add_parser("funcfuzz", help="純量函式的對照測試：同樣的隨機函式呼叫同時送進 Qsql 與 SQLite，兩邊都回答時值與型別必須相同")
    ff.add_argument("--calls", type=int, default=20000)
    ff.add_argument("--seed", type=int, default=1)
    ff.add_argument("--out", help="寫入 JSON 報告的路徑")
    wf = sub.add_parser("writefuzz", help="寫入的對照測試：隨機的資料表定義、限制、衝突、觸發器、外鍵與交易同時送進 Qsql 與 SQLite，結果、計數與每張表的內容必須一致")
    wf.add_argument("--seeds", type=int, default=200, help="資料庫數，每個種子一個")
    wf.add_argument("--statements", type=int, default=40, help="每個資料庫的敘述數")
    wf.add_argument("--first-seed", type=int, default=1)
    wf.add_argument("--show", type=int, default=5, help="印出幾個不一致的資料庫（連同導致不一致的敘述）")
    wf.add_argument("--out", help="寫入 JSON 報告的路徑")
    sub.add_parser("systems", help="列出可測的系統")
    bp = sub.add_parser("bench", help="和常見方案比較（SQLite、DuckDB、LanceDB、Chroma）：載入、大小、記憶體、檢索品質與速度、過濾、寫入後立即查詢")
    bsub = bp.add_subparsers(dest="bench_cmd", required=True)
    bprep = bsub.add_parser("prepare", help="準備所有系統共用的資料：語料、問題抽樣、精確答案、jieba 斷詞")
    bprep.add_argument("--corpus", required=True, help="資料集描述檔（JSON，見 realdata.py）")
    bprep.add_argument("--out", default="runs/bench/data")
    bprep.add_argument("--queries", type=int, default=2000)
    bprep.add_argument("--filter-queries", type=int, default=200)
    bprep.add_argument("--seed", type=int, default=42)
    brun = bsub.add_parser("run", help="依序執行各系統（每個系統、每個階段一個行程）")
    brun.add_argument("--data", default="runs/bench/data")
    brun.add_argument("--out", default="runs/bench")
    brun.add_argument("--systems", default="all", help="例如 qsql:default,sqlite:jieba；預設全部")
    brun.add_argument("--phases", default="load,query,fresh")
    brun.add_argument("--keep", action="store_true", help="保留各系統建出來的資料庫")
    brel = bsub.add_parser("relational", help="關聯式 SQL：同樣的敘述在 Qsql 與 SQLite 上量速度與檔案大小")
    brel.add_argument("--rows", type=int, default=200_000)
    brel.add_argument("--out", default="runs/bench")
    brep = bsub.add_parser("report", help="把結果整理成 markdown 報告")
    brep.add_argument("--out", default="runs/bench")
    brep.add_argument("--report", help="報告的路徑；預設寫到 --out 下的 report.md")
    args = ap.parse_args(argv)
    if args.cmd == "run":
        return cmd_run(args)
    if args.cmd == "bench":
        return cmd_bench(args)
    if args.cmd == "sqlfuzz":
        from dataclasses import asdict

        from .sqlfuzz import run as run_fuzz

        r = run_fuzz(args.seeds, args.statements, args.first_seed)
        print(
            f"sqlfuzz：{r.seeds} 個種子、{r.statements} 個敘述（查詢 {r.queries}、寫入 {r.writes}），整表比對 {r.table_checks} 次，"
            f"checkpoint／重開 {r.reopens} 次，兩邊都拒絕 {r.both_failed} 個，不一致 {len(r.mismatches)} 個，{r.seconds:.1f} 秒"
        )
        for m in r.mismatches[:20]:
            print("  -", m)
        if args.keys:
            from .sqlfuzz import run_keys

            k = run_keys(args.keys, first_seed=args.first_seed)
            print(f"鍵與索引：{k.seeds} 個種子、{k.queries} 個查詢，兩邊都拒絕 {k.both_failed} 個，不一致 {len(k.mismatches)} 個，{k.seconds:.1f} 秒")
            for m in k.mismatches[:20]:
                print("  -", m)
            r.mismatches += k.mismatches
        if args.joins:
            from .sqlfuzz import run_joins

            j = run_joins(args.joins, first_seed=args.first_seed)
            print(f"join：{j.seeds} 個種子、{j.queries} 個查詢，結果太大而略過 {j.too_long} 個，兩邊都拒絕 {j.both_failed} 個，不一致 {len(j.mismatches)} 個，{j.seconds:.1f} 秒")
            for m in j.mismatches[:20]:
                print("  -", m)
            r.mismatches += j.mismatches
        if args.out:
            Path(args.out).write_text(json.dumps(asdict(r), ensure_ascii=False, indent=1), encoding="utf-8")
        return 0 if not r.mismatches else 1
    if args.cmd == "funcfuzz":
        return cmd_funcfuzz(args)
    if args.cmd == "writefuzz":
        from dataclasses import asdict

        from .writefuzz import run as run_writes

        r = run_writes(args.first_seed, args.seeds, args.statements, args.show)
        print(f"writefuzz：{r.databases} 個資料庫、{r.statements} 個敘述，不一致 {r.differing} 個，{r.seconds:.1f} 秒")
        for s in r.shown:
            print("  -", s)
        if args.out:
            Path(args.out).write_text(json.dumps(asdict(r), ensure_ascii=False, indent=1), encoding="utf-8")
        return 0 if not r.differing else 1
    if args.cmd == "eval":
        from .evalset import run_eval

        run_dir = run_eval(args.corpus, args.system, args.split, args.max_docs, args.max_queries, args.out, args.seed, profile=args.profile, fit=args.fit)
        print(f"報告：{run_dir / 'report.json'}\n摘要：{run_dir / 'summary.md'}")
        return 0
    if args.cmd == "at7-p1":
        from .acceptance.at7 import compare_modes

        a = json.loads(Path(args.report_a).read_text(encoding="utf-8"))
        b = json.loads(Path(args.report_b).read_text(encoding="utf-8"))
        r = compare_modes(a, b)
        text = json.dumps(r, ensure_ascii=False, indent=1)
        if args.out:
            Path(args.out).write_text(text, encoding="utf-8")
        print(f"AT-7 P1：{'通過' if r['status'] == 'pass' else '失敗'}；比較 {r['checks_compared']} 項檢查，差異 {len(r['differences'])} 項")
        for d in r["differences"]:
            print("  -", d)
        return 0 if r["status"] == "pass" else 1
    if args.cmd == "eval-compare":
        from .evalset import compare_runs, render_comparison as render_eval_comparison

        cmp = compare_runs(args.run_a, args.run_b, args.a_channel, args.b_channel, seed=args.seed)
        text = render_eval_comparison(cmp)
        if args.out:
            Path(args.out).write_text(text, encoding="utf-8")
            Path(args.out).with_suffix(".json").write_text(json.dumps(cmp, ensure_ascii=False, indent=1), encoding="utf-8")
            print(f"比較：{args.out}")
        else:
            print(text)
        return 0
    if args.cmd == "compare":
        return cmd_compare(args)
    if args.cmd == "pg":
        return cmd_pg(args)
    for name, (_, _, preset) in SYSTEMS.items():
        print(f"{name}\t{preset or ''}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

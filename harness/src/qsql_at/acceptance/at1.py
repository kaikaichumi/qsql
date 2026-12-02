"""AT-1 zero-orphan transactional derivation (spec §5 AT-1).

Runs the sync mode: the harness supplies each chunk's vector, as an application with a local
embedding model would. Probes P1-P3 run throughout; C1 kills the system with kill -9 at random
points (mid-transaction, during commit, right after the ack) and checks the restarted state
against the oracle. C2 runs the system's own power-loss simulator. P4/P5 run against an
asynchronous derivation (the system embeds after the commit, when the harness says so) on
systems that report each chunk's embedding state.
"""

from __future__ import annotations

import time
from collections import Counter

import numpy as np

from ..checks import GLOBAL_CODES, Session
from ..corpus import DOC_SPREAD, EMBED_FAIL_MARKER, ClusterSpace, TextGen, canary, rng
from ..oracle import DELETED, PENDING, ROLLED_BACK, SUPERSEDED, Oracle
from ..types import Chunk, Document, Query, Unsupported, chunk_id
from .common import block, check

N_CLUSTERS = 64
K = 10
OPS = ("insert", "update", "delete", "acl")
OP_P = (0.3, 0.4, 0.2, 0.1)
ROLLBACK_P = 0.05
MID_TXN_PROBE_P = 0.1
P1_EVERY = 10
STALE_KEEP = 1000
CRASH_KINDS = ("mid_txn", "during_commit", "after_ack")
C1 = "AT-1/C1"
TARGET_RECALL = 0.95   # approximate probes, for systems that separate the two


class _Pool:
    """Doc ids with O(1) add, remove and random choice."""

    def __init__(self):
        self.items: list[str] = []
        self.pos: dict[str, int] = {}

    def add(self, x: str) -> None:
        if x not in self.pos:
            self.pos[x] = len(self.items)
            self.items.append(x)

    def remove(self, x: str) -> None:
        i = self.pos.pop(x, None)
        if i is None:
            return
        last = self.items.pop()
        if i < len(self.items):
            self.items[i] = last
            self.pos[last] = i

    def choice(self, r) -> str:
        return self.items[int(r.integers(len(self.items)))]

    def __len__(self) -> int:
        return len(self.items)


class _Gen:
    """Multi-chunk documents; every new version re-chunks, so chunk boundaries move."""

    def __init__(self, seed: int, dim: int, n_tenants: int, n_groups: int):
        self.r = rng(seed, "at1-docs")
        self.space = ClusterSpace(dim, N_CLUSTERS, seed)
        self.text = TextGen(seed)
        self.tenants = [f"t{i:02d}" for i in range(n_tenants)]
        self.groups = [f"g:bg:{i}" for i in range(n_groups)]
        self.topic: dict[str, int] = {}
        self.next_id = 0

    def some_groups(self, lo: int, hi: int) -> list[str]:
        k = int(self.r.integers(lo, hi + 1))
        return [self.groups[i] for i in self.r.choice(len(self.groups), size=k, replace=False)]

    def tenant(self) -> str:
        return self.tenants[int(self.r.integers(len(self.tenants)))]

    def new_doc(self, oracle: Oracle) -> Document:
        doc_id = f"d{self.next_id:07d}"
        self.next_id += 1
        self.topic[doc_id] = int(self.r.integers(N_CLUSTERS))
        tenant = self.tenant()
        return self.new_version(oracle, doc_id, tenant, sorted({f"g:t:{tenant}", *self.some_groups(1, 2)}))

    def new_version(self, oracle: Oracle, doc_id: str, tenant: str, acl: list[str]) -> Document:
        r = self.r
        version = oracle.new_version(doc_id)
        n = int(r.integers(1, 9))
        vecs = self.space.sample(np.full(n, self.topic[doc_id]), r, DOC_SPREAD)
        chunks = [Chunk(j, self.text.chunk_text(r, chunk_id(doc_id, version, j), int(r.integers(20, 61))), vecs[j]) for j in range(n)]
        return Document(doc_id, version, tenant, list(acl), {}, chunks)


class _Workload:
    def __init__(self, ctx, remote, oracle: Oracle, gen: _Gen):
        self.ctx, self.remote, self.oracle, self.gen = ctx, remote, oracle, gen
        self.sess = Session(remote, oracle, ctx.violations, "AT-1")
        self.r = rng(ctx.seed, "at1-ops")
        self.pool = _Pool()
        self.principals: list[str] = []
        self.stale: list[Document] = []
        self.stale_seen = 0
        self.stats: Counter = Counter()
        self.approx_methods: Counter = Counter()   # how the system answered P2's approximate probes
        self.crashes: list[dict] = []
        self.diverged = False
        self.approx = "approx" in (ctx.capabilities or [])

    def load(self, n_docs: int, n_users: int) -> None:
        docs = [self.gen.new_doc(self.oracle) for _ in range(n_docs)]
        users = {f"u{i}": sorted({f"g:t:{self.gen.tenant()}", *self.gen.some_groups(1, 3)}) for i in range(n_users)}
        self.sess.bulk_load(docs, users)
        for d in docs:
            self.pool.add(d.doc_id)
        self.principals = list(users)

    def run(self, n_ops: int, n_crashes: int) -> None:
        points = sorted(self.r.choice(n_ops, size=min(n_crashes, n_ops), replace=False).tolist())
        done = 0
        while done < n_ops and not self.diverged:
            kind = None
            if points and done >= points[0]:
                points.pop(0)
                kind = CRASH_KINDS[int(self.r.integers(len(CRASH_KINDS)))]
            done += self._txn(kind)
            self.stats["txns"] += 1
        self.stats["ops"] = done
        if not self.diverged:
            self._verify("final")

    def _txn(self, crash_kind: str | None) -> int:
        r, o, sess = self.r, self.oracle, self.sess
        size = int(r.integers(1, 21))
        sess.begin()
        final: dict[str, Document | None] = {}
        replaced: dict[str, Document] = {}
        staged: list[Document] = []
        for _ in range(size):
            kind = OPS[int(r.choice(len(OPS), p=OP_P))]
            if kind == "insert" or not len(self.pool):
                d = self.gen.new_doc(o)
                sess.put(d)
                final[d.doc_id] = d
                staged.append(d)
                continue
            doc_id = self.pool.choice(r)
            current = o.live.get(doc_id)
            if kind in ("update", "delete") and current is not None and doc_id not in replaced:
                replaced[doc_id] = current
            if kind == "update":
                base = final.get(doc_id) or current
                d = self.gen.new_version(o, doc_id, base.tenant, sorted(o.doc_acl.get(doc_id, set(base.acl))))
                sess.put(d)
                final[doc_id] = d
                staged.append(d)
            elif kind == "delete":
                sess.delete(doc_id)
                final[doc_id] = None
            else:
                self._acl_change(doc_id)
        if staged and r.random() < MID_TXN_PROBE_P:
            picks = [staged[int(r.integers(len(staged)))] for _ in range(3)]
            sess.search_batch([Query("lexical", K, text=canary(d.chunk_id(0))) for d in picks])   # PHANTOM if visible
            self.stats["mid_txn_probes"] += len(picks)

        if crash_kind in ("mid_txn", "during_commit"):
            self._crash(crash_kind, final, replaced)
            return size
        # an after-ack crash point needs a commit to crash after, or the point would be lost
        if r.random() < ROLLBACK_P and crash_kind != "after_ack":
            sess.rollback()
            self.stats["rollbacks"] += 1
            sess.search_batch([Query("lexical", K, text=canary(cid)) for d in staged[:5] for cid in d.chunk_ids()[:2]])
            return size
        sess.commit()
        self.stats["commits"] += 1
        self._committed(final, replaced)
        if crash_kind == "after_ack":
            self._crash(crash_kind, None, {})
        elif self.stats["commits"] % P1_EVERY == 0:
            self._p1()
        return size

    def _acl_change(self, doc_id: str) -> None:
        present = sorted(g for g in self.oracle.doc_acl.get(doc_id, set()) if g.startswith("g:bg:"))
        if present and self.r.random() < 0.5:
            self.sess.revoke(doc_id, present[int(self.r.integers(len(present)))])
        else:
            self.sess.grant(doc_id, self.gen.groups[int(self.r.integers(len(self.gen.groups)))])
        self.stats["acl_ops"] += 1

    def _committed(self, final: dict, replaced: dict) -> None:
        """Update bookkeeping after a commit, then run P2 (new versions found) and P1 (old ones gone)."""
        for doc_id, d in final.items():
            if d is None:
                self.pool.remove(doc_id)
            else:
                self.pool.add(doc_id)
        for old in replaced.values():
            self._remember_stale(old)
        qs, expect = [], []
        for d in final.values():
            if d is None:
                continue
            for cid in d.chunk_ids():
                qs.append(Query("lexical", K, text=canary(cid)))
                expect.append(("lexical", cid))
            qs.append(Query("dense", K, vector=d.chunks[0].vector))
            expect.append(("dense", d.chunk_id(0)))
            if self.approx:
                qs.append(Query("dense", K, vector=d.chunks[0].vector, approx=TARGET_RECALL))
                expect.append(("dense_approx", d.chunk_id(0)))
            if self.principals:
                p = self.principals[int(self.r.integers(len(self.principals)))]
                qs.append(Query("lexical", K, principal=p, text=canary(d.chunk_id(0))))
                expect.append(("lexical_acl", d.chunk_id(0)) if self.oracle.visible(p, d.doc_id) else None)
        for old in replaced.values():
            qs += [Query("lexical", K, text=canary(cid)) for cid in old.chunk_ids()]
            expect += [None] * len(old.chunks)
            qs.append(Query("dense", K, vector=old.chunks[0].vector))
            expect.append(None)
            if self.approx:
                qs.append(Query("dense", K, vector=old.chunks[0].vector, approx=TARGET_RECALL))
                expect.append(None)
        for e, res in zip(expect, self.sess.search_batch(qs)):
            if e is None:
                continue
            channel, cid = e
            self.stats[f"p2_{channel}"] += 1
            if channel == "dense_approx":
                self.approx_methods[res.method or "unreported"] += 1
            if any(h.chunk_id == cid for h in res.hits):
                continue
            if channel == "dense_approx" and any(row[0] == cid for row in self.remote.scan("dense")):
                self.stats["approx_miss_stored"] += 1     # indexed, just not found: approximation, not lag
                continue
            self.ctx.violations.add("AT-1", "MISSING_COMMITTED", channel=channel, chunk_id=cid, **self._diagnose(channel, cid))

    def _diagnose(self, channel: str, cid: str) -> dict:
        """Tell a derivation gap (not stored) from an approximate-search miss (stored, not returned)."""
        if channel not in ("dense", "dense_approx"):
            return {}
        doc_id, _, ordinal = cid.split("#")
        stored = any(row[0] == cid for row in self.remote.scan("dense"))
        wider = self.sess.search(Query("dense", 100, vector=self.oracle.live[doc_id].chunks[int(ordinal)].vector))
        self.stats["dense_miss"] += 1
        self.stats["dense_miss_stored"] += stored
        return {"stored_in_index": stored, "found_with_k100": any(h.chunk_id == cid for h in wider.hits)}

    def _remember_stale(self, d: Document) -> None:
        self.stale_seen += 1
        if len(self.stale) < STALE_KEEP:
            self.stale.append(d)
        else:
            j = int(self.r.integers(self.stale_seen))
            if j < STALE_KEEP:
                self.stale[j] = d

    def _p1(self) -> None:
        """Superseded and deleted versions must stay unreachable on every channel."""
        if not self.stale:
            return
        picks = [self.stale[int(self.r.integers(len(self.stale)))] for _ in range(10)]
        qs = [Query("lexical", K, text=canary(cid)) for d in picks for cid in d.chunk_ids()]
        qs += [Query("dense", K, vector=d.chunks[0].vector) for d in picks]
        if self.approx:
            qs += [Query("dense", K, vector=d.chunks[0].vector, approx=TARGET_RECALL) for d in picks]
        self.sess.search_batch(qs)
        self.stats["p1_probes"] += len(qs)

    def _crash(self, kind: str, final: dict | None, replaced: dict) -> None:
        if kind == "during_commit":
            self.remote.commit_nowait()
            time.sleep(float(self.r.uniform(0.0, 0.003)))
        self.remote.kill()
        self.ctx.server_crash(self.remote)
        self.remote.restart()
        outcome = self._verify(kind)
        if outcome == "committed" and final is not None:
            for doc_id, d in final.items():
                if d is None:
                    self.pool.remove(doc_id)
                else:
                    self.pool.add(doc_id)
            for old in replaced.values():
                self._remember_stale(old)
        self.crashes.append({"kind": kind, "outcome": outcome})
        if not self.diverged:
            self._p1()

    def _verify(self, kind: str) -> str:
        """Compare everything stored (base rows, each index, ACL) with the oracle."""
        o, v = self.oracle, self.ctx.violations
        before = v.total(C1)
        actual = {row[0] for row in self.remote.scan("base")}
        acl = {tuple(row) for row in self.remote.scan("acl")}
        outcome = "clean"
        if o.in_txn:
            if (actual, acl) == (o.live_chunk_ids(), o.acl_pairs()):
                o.rollback()
                outcome = "rolled_back"
            elif (actual, acl) == o.outcome_if_committed():
                if kind != "during_commit":
                    v.add(C1, "PHANTOM", kind=kind, detail="an uncommitted transaction survived the crash")
                o.commit()
                outcome = "committed"
            else:
                staged_docs = {op[1].doc_id if op[0] == "put" else op[1] for op in o._staged or [] if op[0] in ("put", "delete")}
                v.add(C1, "PARTIAL_TXN", kind=kind, docs=len(staged_docs))
                o.rollback()
        expected = o.live_chunk_ids()
        for cid in sorted(expected - actual):
            v.add(C1, "LOST_ACK", kind=kind, chunk_id=cid)
        for cid in sorted(actual - expected):
            fate = o.fate.get(o.owner[cid]) if cid in o.owner else None
            code = {SUPERSEDED: "STALE_VERSION", DELETED: "STALE_DELETED", PENDING: "PHANTOM", ROLLED_BACK: "PHANTOM"}.get(fate, "ORPHAN")
            v.add(C1, code, kind=kind, chunk_id=cid)
        expected_acl = o.acl_pairs()
        for pair in sorted(expected_acl - acl):
            v.add(C1, "LOST_ACK", kind=kind, acl=list(pair))
        for pair in sorted(acl - expected_acl):
            v.add(C1, "PHANTOM", kind=kind, acl=list(pair))
        for channel in ("lexical", "dense"):
            stored = {row[0] for row in self.remote.scan(channel)}
            for cid in sorted(stored - actual):
                v.add(C1, "ORPHAN", kind=kind, channel=channel, chunk_id=cid)
            for cid in sorted(actual - stored):
                v.add(C1, "MISSING_COMMITTED", kind=kind, channel=channel, chunk_id=cid)
        if v.total(C1) > before:
            self.diverged = True     # the oracle no longer describes the system; stop the workload
            return "violation"
        return outcome


def _c2(ctx, remote_caps: list[str], seed: int, crashes: int) -> dict:
    """Power loss: the system's deterministic simulator, when it has one (the file's I/O layer
    keeps, drops or tears every unsynced write at each crash); otherwise LazyFS, which needs
    Linux. At least 200 crash points on the standard tier (spec), scaled with the suite."""
    if "powercut_sim" not in remote_caps:
        return check("not_run", reason="斷電模擬需要 Linux 與 LazyFS（系統沒有自帶的 I/O 模擬器）")
    rounds, per_round = max(2, crashes // 2), 6
    remote = ctx.adapter("AT-1", "c2", dim=8, attr_schema={})
    try:
        t0 = time.perf_counter()
        r = remote.powercut_simulation(seed=seed, rounds=rounds, crashes=per_round)
        seconds = time.perf_counter() - t0
    finally:
        remote.close()
    bad = len(r.get("violations", []))
    return check(
        "pass" if bad == 0 else "fail",
        simulator="engine I/O simulator (unsynced writes kept, dropped or torn per sector)",
        crash_points=r.get("crash_points"),
        outcomes={"acked_only": r.get("acked_only"), "in_flight_kept": r.get("in_flight_kept")},
        writes={"kept": r.get("writes_kept"), "dropped": r.get("writes_dropped"), "torn": r.get("writes_torn")},
        commits=r.get("commits"),
        checkpoints=r.get("checkpoints"),
        violations=r.get("violations", [])[:20],
        seconds=round(seconds, 2),
    )


def _p45(ctx) -> tuple[dict, dict]:
    """P4 and P5 against an asynchronous derivation: the harness writes documents, lets the
    system's model catch up at chosen moments, and makes the model refuse some texts. After
    every step each live chunk must be pending, failed or current exactly as the reference
    says (P4), and a chunk without a vector must still come back from a hybrid and a lexical
    search for its own words, flagged `pending_embedding` (P5)."""
    s = ctx.suite
    remote = ctx.adapter("AT-1", "p45", dim=s.dim, attr_schema={}, embedding="async")
    try:
        if "embedding_state" not in remote.capabilities():
            return (check("unsupported", reason="系統沒有非同步衍生與 embedding 狀態查詢"), check("unsupported", reason="系統沒有 pending embedding 的標示"))
        r = rng(ctx.seed, "at1-p45")
        space, text = ClusterSpace(s.dim, N_CLUSTERS, ctx.seed), TextGen(ctx.seed)
        versions: Counter = Counter()
        docs: dict[str, Document] = {}
        expected: dict[str, str] = {}
        problems: list[dict] = []
        unflagged: list[dict] = []
        probes: Counter = Counter()

        def make(doc_id: str) -> Document:
            versions[doc_id] += 1
            v, k = versions[doc_id], int(r.integers(1, 4))
            vecs = space.sample(np.full(k, int(r.integers(N_CLUSTERS))), r, DOC_SPREAD)
            chunks = []
            for j in range(k):
                words = text.chunk_text(r, chunk_id(doc_id, v, j), int(r.integers(20, 41)))
                chunks.append(Chunk(j, words + (f" {EMBED_FAIL_MARKER}" if r.random() < 0.1 else ""), vecs[j]))
            return Document(doc_id, v, "t00", ["g:all"], {}, chunks)

        def forget(doc_id: str) -> None:
            old = docs.pop(doc_id, None)
            for cid in old.chunk_ids() if old else []:
                expected.pop(cid, None)

        def write(batch: list[Document], gone: list[str]) -> None:
            remote.begin()
            remote.put_documents(batch)
            for d in gone:
                remote.delete_document(d)
            remote.commit()
            for d in gone:
                forget(d)
            for d in batch:
                forget(d.doc_id)
                docs[d.doc_id] = d
                expected.update({cid: "pending" for cid in d.chunk_ids()})

        def embed() -> dict:
            out = remote.embed_pending()
            for cid, state in expected.items():
                if state == "pending":
                    d = docs[cid.rsplit("#", 2)[0]]
                    expected[cid] = "failed" if EMBED_FAIL_MARKER in d.chunks[int(cid.rsplit("#", 1)[1])].text else "current"
            return out

        def p4(stage: str) -> None:
            st = remote.retrieval_status()
            got = st["states"]
            probes["p4_chunks"] += len(got)
            reported = {k: v for k, v in st["counts"].items() if v}
            if got != expected or reported != dict(Counter(got.values())) or not st.get("model") or set(got.values()) - {"pending", "failed", "current"}:
                differing = sorted(c for c in set(got) | set(expected) if got.get(c) != expected.get(c))
                problems.append({"stage": stage, "expected": dict(Counter(expected.values())), "got": dict(Counter(got.values())), "reported_counts": reported,
                                 "differing": len(differing), "examples": differing[:3], "model": st.get("model")})

        def p5(stage: str, sample: int = 24) -> None:
            for want_flag in (True, False):
                pool = sorted(c for c, state in expected.items() if (state != "current") == want_flag)
                picked = [pool[i] for i in r.choice(len(pool), size=min(sample, len(pool)), replace=False)] if pool else []
                for cid in picked:
                    chunk = docs[cid.rsplit("#", 2)[0]].chunks[int(cid.rsplit("#", 1)[1])]
                    word = canary(cid)
                    results = remote.search_batch([Query("hybrid", K, text=word, vector=chunk.vector), Query("lexical", K, text=word)])
                    for channel, res in zip(("hybrid", "lexical"), results):
                        probes[f"p5_{channel}"] += 1
                        hit = next((h for h in res.hits if h.chunk_id == cid), None)
                        if hit is None:
                            ctx.violations.add("AT-1", "SILENT_PENDING_DROP" if want_flag else "MISSING_COMMITTED", stage=stage, channel=channel, chunk_id=cid, state=expected[cid])
                        elif ("pending_embedding" in hit.flags) != want_flag:
                            unflagged.append({"stage": stage, "channel": channel, "chunk_id": cid, "state": expected[cid], "flags": hit.flags})

        n = max(40, min(400, s.at1_docs // 10))
        ids = [f"p{i:05d}" for i in range(n)]
        for i in range(0, n, 20):
            write([make(d) for d in ids[i:i + 20]], [])
        p4("after the commits")
        p5("after the commits")
        first = embed()
        p4("after the model caught up")
        p5("after the model caught up")
        # a quarter of the documents rewritten, an eighth deleted: old chunks leave with their
        # states, new ones wait
        order = [ids[i] for i in r.permutation(n)]
        write([make(d) for d in order[: n // 4]], order[n // 4: n // 4 + n // 8])
        p4("after rewrites and deletes")
        p5("after rewrites and deletes")
        if "reopen" in (ctx.capabilities or []):
            remote.kill()
            ctx.server_crash(remote)
            remote.restart()
            p4("after kill -9 and restart")
            p5("after kill -9 and restart")
        second = embed()
        p4("after the model caught up again")
        p5("after the model caught up again")
        dropped = ctx.violations.total("AT-1", {"SILENT_PENDING_DROP"})
        counts = dict(Counter(expected.values()))
        return (
            check("pass" if not problems else "fail", stages=5 if "reopen" in (ctx.capabilities or []) else 4, chunk_states_compared=probes["p4_chunks"],
                  final_states=counts, embedded=[first.get("embedded"), second.get("embedded")], failed=[first.get("failed"), second.get("failed")], problems=problems[:10]),
            check("pass" if dropped == 0 and not unflagged else "fail", hybrid_probes=probes["p5_hybrid"], lexical_probes=probes["p5_lexical"], silently_dropped=dropped, wrong_flag=unflagged[:10]),
        )
    finally:
        remote.close()


def run(ctx) -> dict:
    s = ctx.suite
    gen = _Gen(ctx.seed, s.dim, s.tenants, s.bg_groups)
    oracle = Oracle(s.dim, {})
    remote = ctx.adapter("AT-1", dim=s.dim, attr_schema={})
    try:
        w = _Workload(ctx, remote, oracle, gen)
        t0 = time.perf_counter()
        w.load(s.at1_docs, s.bg_users)
        load_s = time.perf_counter() - t0
        t0 = time.perf_counter()
        w.run(s.at1_ops, s.at1_crashes)
        run_s = time.perf_counter() - t0
        queries = w.sess.queries
    finally:
        remote.close()
    p4, p5 = _p45(ctx)

    v = ctx.violations
    stale = v.total("AT-1", {"STALE_DELETED", "STALE_VERSION"})
    missing = v.total("AT-1", {"MISSING_COMMITTED"})
    global_bad = v.total("AT-1", set(GLOBAL_CODES))
    c1_bad = v.total(C1)
    p2_total = sum(n for key, n in w.stats.items() if key.startswith("p2_"))
    checks = {
        "P1": check("pass" if stale == 0 else "fail", stale_hits=stale, probes=w.stats["p1_probes"]),
        "P2": check("pass" if missing == 0 else "fail", missing=missing, probes=p2_total,
                    dense_misses_already_stored=w.stats["dense_miss_stored"],
                    approx_misses_already_stored=w.stats["approx_miss_stored"]),
        "P3": check("pass" if global_bad == 0 else "fail", violations=global_bad, queries=queries),
        "P4": p4,
        "P5": p5,
        "C1": check("pass" if c1_bad == 0 else "fail", crash_points=len(w.crashes),
                    outcomes=dict(Counter(f"{c['kind']}:{c['outcome']}" for c in w.crashes)), violations=v.get(C1)),
        "C2": _c2(ctx, remote_caps=ctx.capabilities or [], seed=ctx.seed, crashes=s.at1_crashes),
        "async": check("not_run", reason="非同步衍生模式（宣告延遲上限 Δ）尚未實作"),
    }
    first_probe = {ch.removeprefix("p2_"): n for ch, n in w.stats.items() if ch.startswith("p2_")}
    return block(
        checks,
        violations={"AT-1": v.get("AT-1"), C1: v.get(C1)},
        metrics={
            "load_seconds": round(load_s, 2),
            "run_seconds": round(run_s, 2),
            "initial_docs": s.at1_docs,
            "stats": dict(w.stats),
            "p2_probes_by_channel": first_probe,
            "p2_approx_methods": dict(w.approx_methods),
            "stopped_early": w.diverged,
        },
        notes=["sync 模式：每個 chunk 的向量由測試工具提供，相當於應用程式在寫入交易中自行計算 embedding。"],
    )

"""Reference model of the committed state: live set, ACL and exact search (spec §3 "oracle").

The oracle mirrors every write the harness sends. Writes are staged per transaction and applied
on commit, so a query issued mid-transaction is judged against committed state only.
"""

from __future__ import annotations

import json
from collections import defaultdict

import numpy as np

from . import filters as flt
from .types import Document, Hit

LIVE, PENDING, SUPERSEDED, DELETED, ROLLED_BACK = "live", "pending", "superseded", "deleted", "rolled_back"


class Oracle:
    def __init__(self, dim: int, attr_schema: dict[str, str], track_words: set[str] | None = None):
        self.dim = dim
        self.attr_schema = dict(attr_schema)
        self.track_words = set(track_words or ())
        self.live: dict[str, Document] = {}
        self.doc_acl: dict[str, set[str]] = {}
        self.members: dict[str, set[str]] = {}
        self.owner: dict[str, tuple[str, int]] = {}       # every chunk id ever sent -> (doc_id, version)
        self.fate: dict[tuple[str, int], str] = {}
        self._next_version: dict[str, int] = defaultdict(int)
        self._staged: list[tuple] | None = None
        self._epoch = 0
        self._mask_cache: dict[tuple, np.ndarray] = {}
        self._vis_cache: dict[str, np.ndarray] = {}
        # one slot per live chunk; slots of dead chunks are recycled
        self._n = 0
        self._free: list[int] = []
        self._vec = np.zeros((0, dim), np.float32)
        self._alive = np.zeros(0, bool)
        self._slot_doc = np.zeros(0, np.int64)
        self._attr = {name: self._empty(kind, 0) for name, kind in self.attr_schema.items()}
        self._attr["tenant"] = self._empty("text", 0)
        self._slot_of: dict[str, int] = {}
        self._slot_cid: list[str | None] = []
        self._slot_words: dict[int, set[str]] = {}
        self._word_slots: dict[str, set[int]] = defaultdict(set)
        self._doc_index: dict[str, int] = {}
        self._group_docs: dict[str, set[int]] = defaultdict(set)

    @staticmethod
    def _empty(kind: str, n: int) -> np.ndarray:
        return np.zeros(n, np.int64) if kind == "int" else np.full(n, "", dtype=object)

    # ---- versions and transactions ----

    def new_version(self, doc_id: str) -> int:
        self._next_version[doc_id] += 1
        return self._next_version[doc_id]

    @property
    def in_txn(self) -> bool:
        return self._staged is not None

    def begin(self) -> None:
        if self._staged is not None:
            raise RuntimeError("nested transaction")
        self._staged = []

    def stage(self, op: tuple) -> None:
        if self._staged is None:
            raise RuntimeError("write outside a transaction")
        if op[0] == "put":
            doc: Document = op[1]
            for cid in doc.chunk_ids():
                self.owner[cid] = (doc.doc_id, doc.version)
            self.fate[(doc.doc_id, doc.version)] = PENDING
        self._staged.append(op)

    def commit(self) -> None:
        ops, self._staged = self._staged or [], None
        for op in ops:
            self._apply(op)
        if ops:
            self._epoch += 1
            self._mask_cache.clear()

    def rollback(self) -> None:
        for op in self._staged or []:
            if op[0] == "put":
                self.fate[(op[1].doc_id, op[1].version)] = ROLLED_BACK
        self._staged = None

    def _apply(self, op: tuple) -> None:
        kind = op[0]
        if kind == "put":
            self._apply_put(op[1])
        elif kind == "delete":
            self._apply_delete(op[1])
        elif kind == "grant":
            self._set_acl(op[1], self.doc_acl.get(op[1], set()) | {op[2]})
        elif kind == "revoke":
            self._set_acl(op[1], self.doc_acl.get(op[1], set()) - {op[2]})
        elif kind == "members":
            self.members[op[1]] = set(op[2])
            self._vis_cache.pop(op[1], None)
        else:
            raise ValueError(f"unknown op {kind!r}")

    def _apply_put(self, doc: Document) -> None:
        old = self.live.get(doc.doc_id)
        if old is not None:
            self.fate[(old.doc_id, old.version)] = SUPERSEDED
            self._kill(old)
        self.live[doc.doc_id] = doc
        self.fate[(doc.doc_id, doc.version)] = LIVE
        di = self._doc_idx(doc.doc_id)
        for c in doc.chunks:
            self._add_slot(doc.chunk_id(c.ordinal), c, di, doc)
        self._set_acl(doc.doc_id, set(doc.acl))

    def _apply_delete(self, doc_id: str) -> None:
        old = self.live.pop(doc_id, None)
        if old is not None:
            self.fate[(doc_id, old.version)] = DELETED
            self._kill(old)
        self._set_acl(doc_id, set())

    def _set_acl(self, doc_id: str, groups: set[str]) -> None:
        di = self._doc_idx(doc_id)
        for g in self.doc_acl.get(doc_id, set()) - groups:
            self._group_docs[g].discard(di)
        for g in groups:
            self._group_docs[g].add(di)
        if groups:
            self.doc_acl[doc_id] = set(groups)
        else:
            self.doc_acl.pop(doc_id, None)
        self._vis_cache.clear()

    def _doc_idx(self, doc_id: str) -> int:
        di = self._doc_index.get(doc_id)
        if di is None:
            di = self._doc_index[doc_id] = len(self._doc_index)
        return di

    def _add_slot(self, cid: str, chunk, di: int, doc: Document) -> None:
        if self._free:
            s = self._free.pop()
        else:
            s = self._n
            self._n += 1
            if s >= len(self._alive):
                self._grow()
            self._slot_cid.append(None)
        self._vec[s] = chunk.vector
        self._alive[s] = True
        self._slot_doc[s] = di
        for name in self.attr_schema:
            self._attr[name][s] = doc.attrs[name]
        self._attr["tenant"][s] = doc.tenant
        self._slot_of[cid] = s
        self._slot_cid[s] = cid
        if self.track_words:
            words = set(chunk.text.split()) & self.track_words
            self._slot_words[s] = words
            for w in words:
                self._word_slots[w].add(s)

    def _kill(self, doc: Document) -> None:
        for cid in doc.chunk_ids():
            s = self._slot_of.pop(cid)
            self._alive[s] = False
            for w in self._slot_words.pop(s, ()):
                self._word_slots[w].discard(s)
            self._free.append(s)

    def _grow(self) -> None:
        cap = max(1024, 2 * len(self._alive))
        self._vec = np.concatenate([self._vec, np.zeros((cap - len(self._vec), self.dim), np.float32)])
        self._alive = np.concatenate([self._alive, np.zeros(cap - len(self._alive), bool)])
        self._slot_doc = np.concatenate([self._slot_doc, np.zeros(cap - len(self._slot_doc), np.int64)])
        for name, arr in self._attr.items():
            kind = "text" if arr.dtype == object else "int"
            self._attr[name] = np.concatenate([arr, self._empty(kind, cap - len(arr))])

    # ---- committed-state queries ----

    def live_chunk_ids(self) -> set[str]:
        return set(self._slot_of)

    def acl_pairs(self) -> set[tuple[str, str]]:
        return {(d, g) for d, groups in self.doc_acl.items() for g in groups}

    def visible(self, principal: str, doc_id: str) -> bool:
        return bool(self.doc_acl.get(doc_id, set()) & self.members.get(principal, set()))

    def _visible_docs(self, principal: str) -> np.ndarray:
        v = self._vis_cache.get(principal)
        if v is None:
            v = np.zeros(len(self._doc_index), bool)
            for g in self.members.get(principal, ()):
                ids = self._group_docs.get(g)
                if ids:
                    v[np.fromiter(ids, np.int64, len(ids))] = True
            self._vis_cache[principal] = v
        return v

    def mask(self, principal: str | None = None, filt: list | None = None) -> np.ndarray:
        """Slots that are live, visible to `principal` and match `filt`."""
        key = (self._epoch, principal, json.dumps(filt))
        cached = self._mask_cache.get(key)
        if cached is not None:
            return cached
        n = self._n
        m = self._alive[:n].copy()
        if filt is not None:
            m &= flt.evaluate(filt, {name: arr[:n] for name, arr in self._attr.items()})
        if principal is not None:
            m &= self._visible_docs(principal)[self._slot_doc[:n]]
        self._mask_cache[key] = m
        return m

    def matches(self, cid: str, filt: list) -> bool:
        s = self._slot_of.get(cid)
        if s is None:
            return False
        return bool(flt.evaluate(filt, {name: arr[s:s + 1] for name, arr in self._attr.items()})[0])

    def classify(self, hit: Hit, principal: str | None = None, filt: list | None = None) -> str | None:
        """Violation code for one returned hit, or None if the hit is legitimate."""
        owner = self.owner.get(hit.chunk_id) if hit.chunk_id else None
        if owner is None or owner != (hit.doc_id, hit.version):
            return "ORPHAN"
        fate = self.fate[owner]
        if fate in (PENDING, ROLLED_BACK):
            return "PHANTOM"
        if fate == DELETED:
            return "STALE_DELETED"
        if fate == SUPERSEDED:
            return "STALE_VERSION"
        if principal is not None and not self.visible(principal, hit.doc_id):
            return "LEAK"
        if filt is not None and not self.matches(hit.chunk_id, filt):
            return "FILTER_MISMATCH"
        return None

    def dense_topk(self, q: np.ndarray, k: int, principal: str | None = None, filt: list | None = None):
        """Exact L2 top-k: (chunk ids, distances, number of eligible chunks). Ties break on chunk id."""
        m = self.mask(principal, filt)
        idx = np.flatnonzero(m)
        if idx.size == 0:
            return [], np.zeros(0), 0
        sims = self._vec[: self._n] @ np.asarray(q, np.float32)
        d = np.sqrt(np.maximum(0.0, 2.0 - 2.0 * sims[idx].astype(np.float64)))
        take = min(k, idx.size)
        part = np.argpartition(d, take - 1)[:take] if take < idx.size else np.arange(idx.size)
        part = sorted(part, key=lambda j: (d[j], self._slot_cid[idx[j]]))
        return [self._slot_cid[idx[j]] for j in part], d[part], int(idx.size)

    def distance(self, cid: str, q: np.ndarray) -> float:
        s = self._slot_of.get(cid)
        if s is None:
            return float("nan")
        return float(np.sqrt(max(0.0, 2.0 - 2.0 * float(self._vec[s] @ np.asarray(q, np.float32)))))

    def lexical_expected(self, words: list[str], principal: str | None = None, filt: list | None = None) -> set[str]:
        """Chunks containing any of `words` (OR semantics); words must be in track_words."""
        m = self.mask(principal, filt)
        slots: set[int] = set()
        for w in words:
            slots |= self._word_slots.get(w, set())
        return {self._slot_cid[s] for s in slots if m[s]}

    def outcome_if_committed(self) -> tuple[set[str], set[tuple[str, str]]]:
        """Live chunk ids and ACL pairs if the staged transaction were committed now."""
        docs: dict[str, Document | None] = {}
        acl: dict[str, set[str]] = {}
        for op in self._staged or []:
            kind = op[0]
            if kind == "put":
                docs[op[1].doc_id] = op[1]
                acl[op[1].doc_id] = set(op[1].acl)
            elif kind == "delete":
                docs[op[1]] = None
                acl[op[1]] = set()
            elif kind in ("grant", "revoke"):
                cur = set(acl.get(op[1], self.doc_acl.get(op[1], set())))
                if kind == "grant":
                    cur.add(op[2])
                else:
                    cur.discard(op[2])
                acl[op[1]] = cur
        chunks = set(self._slot_of)
        for doc_id, d in docs.items():
            old = self.live.get(doc_id)
            if old is not None:
                chunks -= set(old.chunk_ids())
            if d is not None:
                chunks |= set(d.chunk_ids())
        pairs = {(d, g) for d, groups in self.doc_acl.items() if d not in acl for g in groups}
        pairs |= {(d, g) for d, groups in acl.items() for g in groups}
        return chunks, pairs

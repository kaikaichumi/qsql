"""Hosts one adapter in a child process, so the harness can kill -9 it (AT-1 C1) and measure
its memory apart from the oracle's (AT-7 P5).

Protocol: one JSON object per line on stdin and stdout.
    request   {"id": 7, "m": "search_batch", "p": {...}}
    response  {"id": 7, "ok": true, "r": ...}
              {"id": 7, "ok": false, "err": "Unsupported" | "Error", "msg": "...", "tb": "..."}

Usage: python -m qsql_at.driver <system>
"""

from __future__ import annotations

import json
import sys
import traceback

from . import adapter as registry
from .types import Unsupported, doc_from_wire, query_from_wire, result_to_wire

# methods callable with plain JSON keyword arguments
PLAIN = {
    "setup", "open", "teardown", "info", "capabilities", "analyzer_variants", "load_begin", "load_end",
    "begin", "commit", "rollback", "delete_document", "grant", "revoke", "set_membership",
    "retrieval_status", "analyzer_warnings", "probe_analyzer", "powercut_simulation", "checkpoint", "embed_pending",
    "lab_sql", "lab_model", "embed_step", "generations",
}


def dispatch(impl, method: str, params: dict):
    if method == "put_documents":
        impl.put_documents([doc_from_wire(d) for d in params["docs"]])
        return None
    if method == "search_batch":
        return [result_to_wire(r) for r in impl.search_batch([query_from_wire(q) for q in params["queries"]])]
    if method == "scan":
        return [list(row) for row in impl.scan(params["channel"])]
    if method == "set_fusion_profile":
        return impl.set_fusion_profile(params["profile_json"])
    if method == "fusion_profile":
        return impl.fusion_profile()
    if method == "why_not":
        return impl.why_not(query_from_wire(params["query"]), params["chunk_id"])
    if method == "explain":
        return impl.explain(query_from_wire(params["query"]))
    if method == "shutdown":
        if params.get("teardown"):
            impl.teardown()
        else:
            # the data stays, but nothing the adapter started may outlive this driver
            getattr(impl, "release", lambda: None)()
        return None
    if method in PLAIN:
        return getattr(impl, method)(**params)
    raise ValueError(f"unknown method {method!r}")


def main() -> None:
    impl = registry.create(sys.argv[1])
    out = sys.stdout.buffer
    sys.stdout = sys.stderr  # stray prints must not corrupt the protocol stream
    for line in sys.stdin.buffer:
        req = json.loads(line)
        try:
            msg = {"id": req["id"], "ok": True, "r": dispatch(impl, req["m"], req.get("p") or {})}
        except Unsupported as e:
            msg = {"id": req["id"], "ok": False, "err": "Unsupported", "msg": str(e)}
        except Exception as e:  # reported to the harness, which decides what it means
            msg = {"id": req["id"], "ok": False, "err": "Error", "msg": f"{type(e).__name__}: {e}", "tb": traceback.format_exc()}
        out.write(json.dumps(msg).encode() + b"\n")
        out.flush()
        if req["m"] == "shutdown":
            break


if __name__ == "__main__":
    main()

"""Run the examples of the documentation, so that what it shows is what the engine does.

    python docs/check_examples.py [FILE.md ...]      # every *.md of docs/ and the README by default
    python docs/check_examples.py --update FILE.md   # write what the blocks print into their output blocks

Each file is run by itself, from top to bottom, in an empty directory:

* a block marked ``python`` is executed; the blocks of one file share their variables;
* a block marked ``sql`` is run on the connection ``db`` (made by an earlier ``python`` block,
  or opened on ``docs.qsql`` if the file never made one);
* ``sql error`` and ``python error`` mark a block that must fail: the documentation shows what
  is refused;
* a block marked ``output`` right after a ``python`` or ``sql`` block is what that block prints,
  compared line by line (a ``sql`` block prints the rows of its last statement, one tuple a
  line; a block that must fail "prints" the error);
* blocks marked ``no-run``, and every other language (``text``, ``powershell``, ``bash``, ``json``,
  ``toml`` ...), are not run.

Two things a reader has that this program cannot have are stood in for:

* an embedding model server: a small local one answers in the OpenAI shape, and the examples'
  ``http://127.0.0.1:11434`` (where Ollama listens) is pointed at it;
* ``qsql-server``: a file that says ``<!-- needs: qsql-server -->`` gets one started on a data
  directory of its own, and the examples' ``http://127.0.0.1:7433`` is pointed at it. Without
  the program (see QSQL_SERVER_EXE) such a file is skipped, and the summary says so.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OLLAMA = "http://127.0.0.1:11434"
SERVER = "http://127.0.0.1:7433"
NEWLINE = chr(10)
FENCE = re.compile(r"^```([^\n`]*)\n(.*?)^```[ \t]*$", re.S | re.M)


def model_vector(text: str, dim: int) -> list[float]:
    """A stand-in for a model: texts that share characters get vectors that are close."""
    v = [0.0] * dim
    for ch in text:
        v[ord(ch) % dim] += 1.0
    norm = sum(x * x for x in v) ** 0.5 or 1.0
    return [x / norm for x in v]


class _Model(BaseHTTPRequestHandler):
    """POST /v1/embeddings in the OpenAI shape; the dimension follows the model's name."""

    dims = {"bge-m3": 1024, "nomic-embed-text": 768}

    def do_POST(self):  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        dim = self.dims.get(body.get("model"), 8)
        texts = body["input"] if isinstance(body["input"], list) else [body["input"]]
        data = [{"index": i, "embedding": model_vector(t, dim)} for i, t in enumerate(texts)]
        out = json.dumps({"data": data, "model": body.get("model")}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *args):
        pass


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def server_exe() -> Path | None:
    given = os.environ.get("QSQL_SERVER_EXE")
    exe = Path(given) if given else ROOT / "engine" / "target" / "release" / ("qsql-server.exe" if os.name == "nt" else "qsql-server")
    return exe if exe.exists() else None


def blocks(text: str):
    """(language tags, body, line number, where the body is in the text) of every fenced block."""
    for m in FENCE.finditer(text):
        yield m.group(1).split(), m.group(2), text.count(NEWLINE, 0, m.start()) + 1, m.span(2)


def lines(s: str) -> list[str]:
    return [line.rstrip() for line in s.strip(NEWLINE).split(NEWLINE)]


class Failure(Exception):
    pass


def run_file(path: Path, model_url: str, update: bool = False) -> str:
    """Run one file's examples; returns "ok", or "skipped: ...". With `update`, an output
    block that differs from what was printed is rewritten instead of reported."""
    import qsql

    text = path.read_text(encoding="utf-8")
    needs_server = "<!-- needs: qsql-server -->" in text
    exe = server_exe() if needs_server else None
    if needs_server and exe is None:
        return "skipped: qsql-server is not built (cargo build --release -p qsql-server, or set QSQL_SERVER_EXE)"
    here = os.getcwd()
    server = None
    rewrites: list[tuple[tuple[int, int], str]] = []
    tmp = tempfile.mkdtemp(prefix="qsql-docs-")
    os.chdir(tmp)
    swaps = {OLLAMA: model_url}
    space: dict = {"__name__": "__docs__"}
    try:
        if exe is not None:
            port = free_port()
            command = [str(exe), "--data-dir", "server-data", "--port", str(port), "--embedder", f"local,8,{model_url}/v1/embeddings", "--session-timeout", "3"]
            server = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            swaps[SERVER] = f"http://127.0.0.1:{port}"
            for _ in range(100):
                with contextlib.suppress(OSError), socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    break
                time.sleep(0.05)
        last = None  # what the block before printed, for an output block
        for tags, body, line, span in blocks(text):
            where = f"{path.name}:{line}"
            kind = tags[0] if tags else ""
            if kind == "output":
                if last is None:
                    raise Failure(f"{where}: an output block follows nothing that was run")
                want, got = lines(body), lines(last)
                if want != got and update:
                    rewrites.append((span, NEWLINE.join(got) + NEWLINE))
                elif want != got:
                    raise Failure(f"{where}: the output shown is not what the block prints." + NEWLINE + "--- shown" + NEWLINE + NEWLINE.join(want) + NEWLINE + "--- printed" + NEWLINE + NEWLINE.join(got))
                last = None
                continue
            last = None
            if kind not in ("python", "sql") or "no-run" in tags:
                continue
            for shown, real in swaps.items():
                body = body.replace(shown, real)
            fails = "error" in tags
            printed = io.StringIO()
            try:
                with contextlib.redirect_stdout(printed):
                    if kind == "python":
                        exec(compile(body, where, "exec"), space)  # noqa: S102
                    else:
                        if "db" not in space:
                            space["db"] = qsql.connect("docs.qsql")
                        for row in space["db"].execute(body):
                            print(row)
            except Exception as e:  # noqa: BLE001
                if not fails:
                    raise Failure(f"{where}: {type(e).__name__}: {e}") from e
                last = f"{type(e).__name__}: {e}"
                continue
            if fails:
                raise Failure(f"{where}: the block is marked as an error, and nothing failed")
            last = printed.getvalue()
    finally:
        for value in list(space.values()):
            if isinstance(value, qsql.Connection):
                with contextlib.suppress(Exception):
                    value.close()
        space.clear()
        os.chdir(here)
        if server is not None:
            server.terminate()
            with contextlib.suppress(Exception):
                server.wait(timeout=10)
        shutil.rmtree(tmp, ignore_errors=True)
    if rewrites:
        for (start, end), new in sorted(rewrites, reverse=True):
            text = text[:start] + new + text[end:]
        path.write_text(text, encoding="utf-8", newline=NEWLINE)
        return f"ok ({len(rewrites)} output blocks rewritten)"
    return "ok"


def documents() -> list[Path]:
    return [ROOT / "README.md", *sorted((ROOT / "docs").glob("*.md"))]


def main(argv: list[str]) -> int:
    update = "--update" in argv
    files = [Path(a).resolve() for a in argv if a != "--update"] or documents()
    model = ThreadingHTTPServer(("127.0.0.1", 0), _Model)
    threading.Thread(target=model.serve_forever, daemon=True).start()
    model_url = f"http://127.0.0.1:{model.server_address[1]}"
    failed = 0
    for f in files:
        name = f.relative_to(ROOT) if f.is_relative_to(ROOT) else f
        try:
            print(f"{name}: {run_file(f, model_url, update)}")
        except Failure as e:
            failed += 1
            print(f"FAILED {e}")
    model.shutdown()
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

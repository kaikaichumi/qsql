"""Run the examples of the documentation, so that what it shows is what the engine does.

    python docs/check_examples.py [FILE.md ...]      # every *.md of docs/ and the README by default
    python docs/check_examples.py --update FILE.md   # write what the blocks print into their output blocks

Each file is run by itself, from top to bottom, in an empty directory:

* a block marked ``python`` is executed; the blocks of one file share their variables;
* a block marked ``sql`` is run on the connection ``db`` (made by an earlier ``python`` block,
  or opened on ``docs.qsql`` if the file never made one);
* a block marked ``js`` is run by Node.js against the package in bindings/node: the js blocks
  of a file run in one process, in their order (they share their variables, and may ``await``),
  before the file's other blocks. A file with them is skipped when the package's native addon is
  not built (``npm run build`` in bindings/node, or QSQL_NODE_ADDON);
* ``sql error``, ``python error`` and ``js error`` mark a block that must fail: the documentation
  shows what is refused;
* a block marked ``output`` right after a ``python`` or ``sql`` block is what that block prints,
  compared line by line (a ``sql`` block prints the rows of its last statement, one tuple a
  line; a block that must fail "prints" the error);
* a block marked ``console`` holds ``$ qsql ...`` command lines, each followed by what it prints;
  the commands run as ``python -m qsql`` in the same directory (see run_console);
* blocks marked ``no-run``, and every other language (``text``, ``powershell``, ``bash``, ``json``,
  ``toml`` ...), are not run. The ``c`` blocks of docs/c.md are compiled and run by
  ``cargo test -p qsql-c`` (engine/crates/qsql-c/tests/c_programs.rs).

Two things a reader has that this program cannot have are stood in for:

* an embedding model server: a small local one answers in the OpenAI shape, and the examples'
  ``http://127.0.0.1:11434`` (where Ollama listens) is pointed at it;
* ``qsql-server``: a file that says ``<!-- needs: qsql-server -->`` gets one started on a data
  directory of its own, and the examples' ``http://127.0.0.1:7433`` is pointed at it. Without
  the program (see QSQL_SERVER_EXE) such a file is skipped, and the summary says so.

A file whose examples use packages Qsql does not depend on says ``<!-- needs: python NAME
NAME -->``; where one of them is not installed the file is skipped, and the summary says so.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import re
import shlex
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


NODE_PACKAGE = ROOT / "bindings" / "node"


def node_addon() -> Path | None:
    given = os.environ.get("QSQL_NODE_ADDON")
    addon = Path(given) if given else NODE_PACKAGE / "build" / "qsql.node"
    return addon if addon.exists() and shutil.which("node") else None


# The js blocks of a file, in one function: what each prints is kept apart, and a block that
# must fail is run inside a try of its own.
JS_PROLOGUE = """'use strict';
const __format = require('node:util').format;
const __results = [];
let __printed = '';
console.log = (...args) => { __printed += __format(...args) + '\\n'; };
function __mark(error, unexpected) { __results.push({ printed: __printed, error, unexpected }); __printed = ''; }
const __package = %s;
const __require = (id) => require(id === 'qsql' ? __package : id);
__require.resolve = (id, options) => require.resolve(id === 'qsql' ? __package : id, options);
(async (require) => {
"""
JS_EPILOGUE = """
})(__require).then(
  () => process.stdout.write(JSON.stringify({ results: __results })),
  (e) => process.stdout.write(JSON.stringify({ results: __results, failed: String((e && e.stack) || e) })),
);
"""


def run_js(bodies: list[tuple[str, bool]], addon: Path) -> dict:
    """Run js blocks (body, must fail) in order, in one Node.js process in the current
    directory; returns {"results": [{"printed", "error", "unexpected"}], "failed"?}."""
    parts = []
    for body, fails in bodies:
        if fails:
            parts.append("try {\n" + body + "\n__mark('the block is marked as an error, and nothing failed', true);\n} catch (e) { __mark(`${e.name}: ${e.message}`, false); }\n")
        else:
            parts.append(body + "\n__mark(null, false);\n")
    program = JS_PROLOGUE % json.dumps(str(NODE_PACKAGE)) + "".join(parts) + JS_EPILOGUE
    Path("examples.js").write_text(program, encoding="utf-8")
    env = {**os.environ, "QSQL_NODE_ADDON": str(addon)}
    done = subprocess.run(["node", "examples.js"], capture_output=True, timeout=300, env=env)
    try:
        return json.loads(done.stdout.decode("utf-8"))
    except ValueError:
        return {"results": [], "failed": done.stdout.decode("utf-8", "replace") + done.stderr.decode("utf-8", "replace")}


def blocks(text: str):
    """(language tags, body, line number, where the body is in the text) of every fenced block."""
    for m in FENCE.finditer(text):
        yield m.group(1).split(), m.group(2), text.count(NEWLINE, 0, m.start()) + 1, m.span(2)


def lines(s: str) -> list[str]:
    return [line.rstrip() for line in s.strip(NEWLINE).split(NEWLINE)]


class Failure(Exception):
    pass


PROMPTS = ("qsql> ", "   ...> ")


def console_commands(body: str) -> list[tuple[str, list[str], list[str]]]:
    """(command, lines of its standard input from a here-document, lines it prints) of each
    `$ ` line of a console block."""
    out: list = []
    rows = body.split(NEWLINE)
    i = 0
    while i < len(rows):
        if not rows[i].startswith("$ "):
            if rows[i].strip():
                raise Failure(f"a console block must begin with '$ ': {rows[i]!r}")
            i += 1
            continue
        command, here = rows[i][2:], []
        i += 1
        marker = next((w[2:].strip("'\"") for w in shlex.split(command) if w.startswith("<<")), None)
        if marker:
            while i < len(rows) and rows[i] != marker:
                here.append(rows[i])
                i += 1
            i += 1
        printed = []
        while i < len(rows) and not rows[i].startswith("$ "):
            printed.append(rows[i])
            i += 1
        while printed and not printed[-1].strip():
            printed.pop()
        out.append((command, here, printed))
    return out


def run_console(body: str, where: str, update: bool) -> str:
    """Run the `qsql` commands of a console block (as `python -m qsql`, in the directory of
    the file's examples) and compare what they print, standard output and error together,
    with the lines below each command; `…` in a line shown stands for any text (a time).

    A command followed by a session at its prompt (lines beginning with `qsql> `) gets what
    follows the prompts as its input and -interactive, as a terminal would give it. Returns the
    block as the commands print it (for --update)."""
    shown = []
    for command, here, printed in console_commands(body):
        words = shlex.split(command)
        if words[0] != "qsql":
            raise Failure(f"{where}: only qsql commands run in a console block: {command}")
        data = None
        if any(w.startswith("<<") for w in words):
            words = [w for w in words if not w.startswith("<<")]
            data = "".join(line + NEWLINE for line in here)
        elif "<" in words:
            at = words.index("<")
            data = Path(words[at + 1]).read_text(encoding="utf-8")
            words = words[:at] + words[at + 2 :]
        session = data is None and any(line.startswith(PROMPTS[0]) for line in printed)
        if session:
            typed = [line.split("> ", 1)[1] for line in printed if line.startswith(PROMPTS)]
            # the last prompt, left empty, is where the input ended
            if typed and typed[-1] == "" and printed[-1].rstrip() == PROMPTS[0].rstrip():
                typed = typed[:-1]
            data = "".join(t + NEWLINE for t in typed)
        argv = [sys.executable, "-m", "qsql"] + (["-interactive"] if session else []) + words[1:]
        p = subprocess.run(argv, input=(data or "").encode("utf-8"), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=300)
        got = p.stdout.decode("utf-8").replace("\r\n", NEWLINE)
        want = lines(NEWLINE.join(printed)) if any(line.strip() for line in printed) else []
        have = lines(got) if got.strip() else []
        same = len(want) == len(have) and all(re.fullmatch(".*".join(map(re.escape, w.split("…"))), h) for w, h in zip(want, have))
        if not same and not update:
            raise Failure(f"{where}: `{command}` printed something else." + NEWLINE + "--- shown" + NEWLINE + NEWLINE.join(want) + NEWLINE + "--- printed" + NEWLINE + NEWLINE.join(have))
        shown.append("$ " + command)
        if here or any(w.startswith("<<") for w in shlex.split(command)):
            shown += here + [next(w[2:].strip("'\"") for w in shlex.split(command) if w.startswith("<<"))]
        shown += printed if same else have
    return NEWLINE.join(shown) + NEWLINE


def run_file(path: Path, model_url: str, update: bool = False) -> str:
    """Run one file's examples; returns "ok", or "skipped: ...". With `update`, an output
    block that differs from what was printed is rewritten instead of reported."""
    text = path.read_text(encoding="utf-8")
    try:
        import qsql
    except ImportError:
        # a file of js blocks alone runs without the Python package
        if any(tags and tags[0] in ("python", "sql") for tags, *_ in blocks(text)):
            raise
        qsql = None
    packages = re.search(r"<!-- needs: python ([\w. ]+?) -->", text)
    missing = [name for name in (packages.group(1).split() if packages else []) if importlib.util.find_spec(name) is None]
    if missing:
        return f"skipped: not installed: {', '.join(missing)}"
    needs_server = "<!-- needs: qsql-server -->" in text
    exe = server_exe() if needs_server else None
    if needs_server and exe is None:
        return "skipped: qsql-server is not built (cargo build --release -p qsql-server, or set QSQL_SERVER_EXE)"
    has_js = any(tags and tags[0] == "js" and "no-run" not in tags for tags, *_ in blocks(text))
    addon = node_addon() if has_js else None
    if has_js and addon is None:
        return "skipped: the Node.js addon is not built (npm run build in bindings/node, or set QSQL_NODE_ADDON), or node is not on PATH"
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
        js = None
        if has_js:
            bodies = []
            for tags, body, _, _ in blocks(text):
                if tags and tags[0] == "js" and "no-run" not in tags:
                    for shown, real in swaps.items():
                        body = body.replace(shown, real)
                    bodies.append((body, "error" in tags))
            js = run_js(bodies, addon)
            js_at = 0
        last = None  # what the block before printed, for an output block
        elsewhere = False  # the block before is run by another program (C, by cargo test)
        for tags, body, line, span in blocks(text):
            where = f"{path.name}:{line}"
            kind = tags[0] if tags else ""
            if kind == "output":
                if elsewhere:
                    # what a C program prints is compared by the test that runs it
                    elsewhere = False
                    continue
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
            elsewhere = kind == "c"
            if kind == "js" and "no-run" not in tags:
                if js_at >= len(js["results"]):
                    raise Failure(f"{where}: " + js.get("failed", "the block did not run"))
                result = js["results"][js_at]
                js_at += 1
                if result["unexpected"]:
                    raise Failure(f"{where}: {result['error']}")
                last = result["error"] if result["error"] is not None else result["printed"]
                continue
            if kind == "console" and "no-run" not in tags:
                shown = run_console(body, where, update)
                if update and shown != body:
                    rewrites.append((span, shown))
                continue
            if kind not in ("python", "sql") or "no-run" in tags:
                continue
            for shown, real in swaps.items():
                body = body.replace(shown, real)
            fails = "error" in tags
            printed = io.StringIO()
            try:
                with contextlib.redirect_stdout(printed):
                    if kind == "python":
                        exec(compile(body, where, "exec", dont_inherit=True), space)  # noqa: S102 (not with this file's __future__ imports: as a reader's script)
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
            if qsql is not None and isinstance(value, qsql.Connection):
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

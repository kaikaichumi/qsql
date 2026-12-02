"""Every example of the documentation is run (milestone E13): a document that shows something
the engine does not do fails here. The work is done by docs/check_examples.py, which also runs
on its own; a file that needs qsql-server is skipped when the program is not built.
"""

import importlib.util
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[4]
CHECKER = ROOT / "docs" / "check_examples.py"

if CHECKER.exists():
    spec = importlib.util.spec_from_file_location("check_examples", CHECKER)
    check_examples = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(check_examples)
    DOCUMENTS = check_examples.documents()
else:  # the tests installed without the project around them (a source distribution)
    check_examples = None
    DOCUMENTS = []


@pytest.fixture(scope="module")
def model_url():
    server = ThreadingHTTPServer(("127.0.0.1", 0), check_examples._Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()


@pytest.mark.skipif(not DOCUMENTS, reason="the documentation is not beside this package")
@pytest.mark.parametrize("document", DOCUMENTS, ids=lambda p: p.name)
def test_the_examples_of_a_document_run_as_shown(document, model_url):
    try:
        outcome = check_examples.run_file(document, model_url)
    except check_examples.Failure as e:
        pytest.fail(str(e))
    if outcome.startswith("skipped"):
        pytest.skip(outcome)
    assert outcome == "ok"

//! The native half of the Python package: `qsql._native`. `qsql/__init__.py` puts the
//! interface people use on top of it (`qsql.connect`, results as rows) and passes this
//! module's `Database` on as the low-level one, the one the acceptance-test harness drives:
//! there vectors cross the boundary as little-endian float32 bytes, filters and attributes
//! as JSON.

use std::sync::{Arc, Mutex, Weak};

use pyo3::exceptions::{PyConnectionError, PyRuntimeError, PyTimeoutError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use qsql_core::{AttrType, AttrValue, Channel, ChunkInput, Database, DocumentInput, EmbedError, Embedder, Error, Fusion, HttpEmbedder, HttpOptions, Options, Query, Schema, StatsScope, Trust, Value};

/// An engine error as the exception of `qsql._errors` that says what kind it is. Each of
/// those is also the built-in exception this module raised before the package had its own
/// (ValueError, or RuntimeError for the file's troubles), so old `except` clauses still hold.
fn err(e: Error) -> PyErr {
    let (class, file) = match &e {
        Error::Busy(_) => ("BusyError", false),
        Error::NoTransaction | Error::TransactionActive => ("TransactionError", false),
        Error::Storage(_) => ("StorageError", true),
        Error::Corrupt(..) => ("CorruptError", true),
        _ => ("InvalidError", false),
    };
    let message = e.to_string();
    Python::attach(|py| {
        let made = py.import("qsql._errors").and_then(|m| m.getattr(class)).and_then(|c| c.call1((message.as_str(),)));
        match made {
            Ok(exception) => PyErr::from_value(exception),
            // the native module used on its own
            Err(_) if file => PyRuntimeError::new_err(message),
            Err(_) => PyValueError::new_err(message),
        }
    })
}

/// A JSON value as the Python object `json.loads` would make of it.
fn json_to_py(py: Python<'_>, v: &serde_json::Value) -> PyResult<Py<PyAny>> {
    Ok(match v {
        serde_json::Value::Null => py.None(),
        serde_json::Value::Bool(b) => b.into_pyobject(py)?.to_owned().into_any().unbind(),
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.into_pyobject(py)?.into_any().unbind(),
            (_, Some(u), _) => u.into_pyobject(py)?.into_any().unbind(),
            (_, _, f) => f.unwrap_or(f64::NAN).into_pyobject(py)?.into_any().unbind(),
        },
        serde_json::Value::String(s) => s.into_pyobject(py)?.into_any().unbind(),
        serde_json::Value::Array(a) => {
            let items = a.iter().map(|x| json_to_py(py, x)).collect::<PyResult<Vec<_>>>()?;
            PyList::new(py, items)?.into_any().unbind()
        }
        serde_json::Value::Object(o) => {
            let d = PyDict::new(py);
            for (k, x) in o {
                d.set_item(k, json_to_py(py, x)?)?;
            }
            d.into_any().unbind()
        }
    })
}

/// A SQL value as a Python object: NULL as None, a BLOB as bytes, a vector as a list of
/// floats, a JSON value as what `json.loads` gives.
fn value_to_py(py: Python<'_>, v: &Value) -> PyResult<Py<PyAny>> {
    Ok(match v {
        Value::Null => py.None(),
        Value::Bool(b) => b.into_pyobject(py)?.to_owned().into_any().unbind(),
        Value::Int(i) => i.into_pyobject(py)?.into_any().unbind(),
        Value::Float(f) => f.into_pyobject(py)?.into_any().unbind(),
        Value::Text(s) => s.into_pyobject(py)?.into_any().unbind(),
        Value::Blob(b) => PyBytes::new(py, b).into_any().unbind(),
        Value::Vector(x) => PyList::new(py, x.iter().map(|f| *f as f64))?.into_any().unbind(),
        Value::Json(j) => json_to_py(py, j)?,
    })
}

fn floats(b: &[u8]) -> PyResult<Vec<f32>> {
    if !b.len().is_multiple_of(4) {
        return Err(PyValueError::new_err("a vector must be little-endian float32 bytes"));
    }
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

/// A SQL parameter from Python: None, bool, int, float and str as themselves, bytes as a
/// BLOB, a sequence of numbers (a list, a tuple, a NumPy array) as a vector.
fn param(v: &Bound<'_, PyAny>) -> PyResult<Value> {
    if v.is_none() {
        return Ok(Value::Null);
    }
    if v.is_instance_of::<PyBool>() {
        return Ok(Value::Bool(v.extract()?));
    }
    if v.is_instance_of::<PyInt>() {
        return Ok(Value::Int(v.extract()?));
    }
    if v.is_instance_of::<PyFloat>() {
        return Ok(Value::Float(v.extract()?));
    }
    if v.is_instance_of::<PyString>() {
        return Ok(Value::Text(v.extract()?));
    }
    if let Ok(b) = v.cast::<PyBytes>() {
        return Ok(Value::Blob(b.as_bytes().to_vec()));
    }
    match v.extract::<Vec<f32>>() {
        Ok(x) => Ok(Value::Vector(x)),
        Err(_) => Err(PyValueError::new_err(format!("a SQL parameter must be None, bool, int, float, str, bytes or a sequence of numbers, got {}", v.get_type().name()?))),
    }
}

/// A number of seconds from Python.
fn seconds(s: Option<f64>) -> PyResult<Option<std::time::Duration>> {
    match s {
        None => Ok(None),
        Some(s) if s >= 0.0 && s.is_finite() => Ok(Some(std::time::Duration::from_secs_f64(s))),
        Some(_) => Err(PyValueError::new_err("a timeout is a number of seconds, zero or more")),
    }
}

fn attrs_from_json(json: &str) -> PyResult<Vec<(String, AttrValue)>> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let obj = v.as_object().ok_or_else(|| PyValueError::new_err("attributes must be a JSON object"))?;
    obj.iter()
        .map(|(k, v)| {
            let value = match v {
                serde_json::Value::String(s) => AttrValue::Text(s.clone()),
                v => AttrValue::Int(v.as_i64().ok_or_else(|| PyValueError::new_err(format!("attribute {k:?} must be an integer or a string")))?),
            };
            Ok((k.clone(), value))
        })
        .collect()
}

/// An embedding model written in Python: `model(texts: list[str], query: bool)` returns one
/// sequence of floats per text. The engine calls it from the thread that commits (a
/// synchronous index) or from its background thread (an asynchronous one).
///
/// What it raises is why it failed. Python's own words for "no answer", ConnectionError
/// (refused, reset, aborted) and TimeoutError with their subclasses, are taken as that
/// (`EmbedError::unavailable`): the texts wait instead of being marked as failed, and
/// queries leave the model alone for a moment. Any other exception may be about the texts.
struct PyEmbedder {
    dim: usize,
    model: Py<PyAny>,
}

impl Embedder for PyEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[String], query: bool) -> Result<Vec<Vec<f32>>, EmbedError> {
        Python::attach(|py| {
            let out = self.model.bind(py).call1((texts.to_vec(), query)).map_err(|e| {
                let unavailable = e.is_instance_of::<PyConnectionError>(py) || e.is_instance_of::<PyTimeoutError>(py);
                EmbedError { message: e.to_string(), unavailable }
            })?;
            out.extract::<Vec<Vec<f32>>>().map_err(|e| format!("the model must return one sequence of floats per text: {e}").into())
        })
    }
}

/// The open databases, so that their background threads can be stopped before the
/// interpreter shuts down (a thread that asks for the interpreter after that never returns).
static LIVE: Mutex<Vec<Weak<Database>>> = Mutex::new(Vec::new());

fn track(db: Database) -> PyDatabase {
    let inner = Arc::new(db);
    let mut live = LIVE.lock().unwrap();
    live.retain(|w| w.strong_count() > 0);
    live.push(Arc::downgrade(&inner));
    PyDatabase { inner }
}

/// Stop the background embedding threads of every open database (registered with atexit).
#[pyfunction]
fn _stop_background(py: Python<'_>) {
    let open: Vec<Arc<Database>> = LIVE.lock().unwrap().iter().filter_map(Weak::upgrade).collect();
    py.detach(move || open.iter().for_each(|db| db.stop_background()));
}

#[pyclass(name = "Database", module = "qsql", frozen)]
struct PyDatabase {
    inner: Arc<Database>,
}

impl Drop for PyDatabase {
    fn drop(&mut self) {
        // the embedding thread may be waiting for the interpreter to call a Python model:
        // let it finish its batch before the database closes
        if self.inner.background_running() {
            let db = self.inner.clone();
            Python::attach(|py| py.detach(move || db.stop_background()));
        }
    }
}

impl PyDatabase {
    #[allow(clippy::too_many_arguments)]
    fn query(
        &self,
        channel: &str,
        k: usize,
        principal: Option<String>,
        text: Option<String>,
        vector: Option<&[u8]>,
        filters_json: Option<&str>,
        approx: Option<f64>,
        fusion: Option<&str>,
        window: Option<usize>,
    ) -> PyResult<Query> {
        let filter = filters_json.map(|f| self.inner.parse_filter(f)).transpose().map_err(err)?;
        Ok(Query {
            channel: Channel::parse(channel).map_err(err)?,
            k,
            principal,
            text,
            vector: vector.map(floats).transpose()?,
            filter,
            approx,
            fusion: fusion.map(Fusion::parse).transpose().map_err(err)?,
            window,
        })
    }
}

#[pymethods]
impl PyDatabase {
    /// Create a new database file. `attrs` lists (name, "int" | "text") document attributes.
    /// `memory_budget` (bytes) bounds what the open database keeps in memory; None keeps
    /// everything loaded. `checkpoint_bytes` is the log size between automatic checkpoints.
    /// `dim` 0 makes a database whose documents have no vectors (tables and retrieval
    /// indexes over them bring their own). `manual_embedding` leaves chunks that wait for an
    /// asynchronous model to `embed_pending()` instead of a background thread.
    /// `keep_free_pages` leaves the file at its size when it is closed (see `vacuum`).
    #[staticmethod]
    #[pyo3(signature = (path, dim, attrs, analyzer = "zh_tw", stats_scope = "tenant", memory_budget = None, checkpoint_bytes = None, manual_embedding = false, busy_timeout = None, keep_free_pages = false))]
    #[allow(clippy::too_many_arguments)]
    fn create(
        path: &str,
        dim: usize,
        attrs: Vec<(String, String)>,
        analyzer: &str,
        stats_scope: &str,
        memory_budget: Option<usize>,
        checkpoint_bytes: Option<u64>,
        manual_embedding: bool,
        busy_timeout: Option<f64>,
        keep_free_pages: bool,
    ) -> PyResult<Self> {
        let attrs = attrs
            .into_iter()
            .map(|(name, kind)| Ok((name, AttrType::parse(&kind).map_err(err)?)))
            .collect::<PyResult<Vec<_>>>()?;
        let schema = Schema { dim, attrs, analyzer: analyzer.to_string(), stats_scope: StatsScope::parse(stats_scope).map_err(err)? };
        let options = Options { memory_budget, checkpoint_bytes, io: None, manual_embedding, busy_timeout: seconds(busy_timeout)?, keep_free_pages, ..Options::default() };
        Ok(track(Database::create_with(path, schema, options).map_err(err)?))
    }

    /// Open a database file. `busy_timeout` (seconds, default 5) is how long a statement
    /// waits for the write transaction of another thread before it fails as busy.
    #[staticmethod]
    #[pyo3(signature = (path, memory_budget = None, checkpoint_bytes = None, manual_embedding = false, busy_timeout = None, keep_free_pages = false))]
    fn open(py: Python<'_>, path: &str, memory_budget: Option<usize>, checkpoint_bytes: Option<u64>, manual_embedding: bool, busy_timeout: Option<f64>, keep_free_pages: bool) -> PyResult<Self> {
        let options = Options { memory_budget, checkpoint_bytes, io: None, manual_embedding, busy_timeout: seconds(busy_timeout)?, keep_free_pages, ..Options::default() };
        Ok(track(py.detach(|| Database::open_with(path, options)).map_err(err)?))
    }

    /// Whether the calling thread has a write transaction open.
    fn in_transaction(&self) -> bool {
        self.inner.in_transaction()
    }

    /// Run SQL and return each statement's result as a tuple (columns, rows, strategy, plan,
    /// eligible, estimated_recall, fallback): the rows are tuples of Python values (NULL as
    /// None, a BLOB as bytes, a vector as a list of floats, JSON as dicts and lists); the
    /// last five describe the statement's `retrieve()`, and are None without one (fallback
    /// also when the retrieval was answered in full). Parameters as for `sql`, written `?`
    /// or `$1, $2, ...` in the text.
    #[pyo3(signature = (sql, params = None))]
    #[allow(clippy::type_complexity)]
    fn execute(&self, py: Python<'_>, sql: &str, params: Option<Vec<Bound<'_, PyAny>>>) -> PyResult<Vec<(Vec<String>, Py<PyList>, Option<String>, Py<PyAny>, Option<usize>, Option<f64>, Option<String>)>> {
        let params: Vec<Value> = params.unwrap_or_default().iter().map(param).collect::<PyResult<_>>()?;
        let results = py.detach(|| self.inner.sql(sql, &params)).map_err(err)?;
        let mut out = Vec::with_capacity(results.len());
        for r in results {
            let rows = PyList::empty(py);
            for row in &r.rows {
                let values = row.iter().map(|v| value_to_py(py, v)).collect::<PyResult<Vec<_>>>()?;
                rows.append(PyTuple::new(py, values)?)?;
            }
            let plan = match &r.plan {
                Some(plan) => json_to_py(py, &serde_json::to_value(plan).map_err(|e| PyRuntimeError::new_err(e.to_string()))?)?,
                None => py.None(),
            };
            out.push((r.columns, rows.unbind(), r.strategy, plan, r.eligible, r.estimated_recall, r.fallback));
        }
        Ok(out)
    }

    /// Register an embedding model under `name`: `model(texts, query)` returns one sequence
    /// of `dim` floats per text. Retrieval indexes declared `EMBED WITH 'name'` embed their
    /// rows and the texts of their queries with it.
    fn register_embedder(&self, py: Python<'_>, name: &str, dim: usize, model: Py<PyAny>) {
        let embedder = Arc::new(PyEmbedder { dim, model });
        py.detach(|| self.inner.register_embedder(name, embedder));
    }

    /// Register a model served over HTTP or HTTPS in the OpenAI embeddings shape (Ollama,
    /// llama.cpp, text-embeddings-inference, vLLM, a hosted API, ...): no Python runs per
    /// call. `model` is the name sent to the endpoint (default: `name`); `api_key` is sent
    /// as a bearer token, `headers` (a dict) as further request headers. `ca` says whose
    /// certificates an https endpoint is believed on: "system" (the default: what the
    /// operating system trusts), "bundled" (the list compiled in), or the path of a PEM file
    /// (a private authority, and only it). `timeout` is in seconds for one call,
    /// `query_timeout` for the call that embeds a query's text.
    #[pyo3(signature = (name, dim, url, model = None, api_key = None, headers = None, ca = None, timeout = None, query_timeout = None))]
    #[allow(clippy::too_many_arguments)]
    fn register_http_embedder(
        &self,
        py: Python<'_>,
        name: &str,
        dim: usize,
        url: &str,
        model: Option<&str>,
        api_key: Option<String>,
        headers: Option<std::collections::BTreeMap<String, String>>,
        ca: Option<&str>,
        timeout: Option<f64>,
        query_timeout: Option<f64>,
    ) -> PyResult<()> {
        if timeout.is_some_and(|t| t <= 0.0) || query_timeout.is_some_and(|t| t <= 0.0) {
            return Err(PyValueError::new_err("timeout and query_timeout must be positive numbers of seconds"));
        }
        let options = HttpOptions {
            api_key,
            headers: headers.unwrap_or_default().into_iter().collect(),
            trust: Trust::parse(ca.unwrap_or("system")),
            timeout: seconds(timeout)?,
            query_timeout: seconds(query_timeout)?,
        };
        let embedder = Arc::new(HttpEmbedder::with_options(url, model.unwrap_or(name), dim, options).map_err(err)?);
        py.detach(|| self.inner.register_embedder(name, embedder));
        Ok(())
    }

    /// One step of the background work, for a database opened with manual_embedding: a batch
    /// of rows into every generation being filled and one batch of embeddings per index;
    /// returns {"filled", "embedded", "failed", "waiting", "outage"} as JSON.
    fn embed_step(&self, py: Python<'_>) -> PyResult<String> {
        let progress = py.detach(|| self.inner.embed_step()).map_err(err)?;
        serde_json::to_string(&progress).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Fill the generations being built and embed the chunks that wait for a registered
    /// model, until nothing more can be done now; returns {"filled", "embedded", "failed",
    /// "waiting", "outage"} as JSON.
    fn embed_pending(&self, py: Python<'_>) -> PyResult<String> {
        let progress = py.detach(|| self.inner.embed_pending()).map_err(err)?;
        serde_json::to_string(&progress).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// The retrieval indexes over tables with the state of their embeddings, as JSON.
    fn retrieval_status_json(&self, py: Python<'_>) -> PyResult<String> {
        let status = py.detach(|| self.inner.retrieval_status());
        serde_json::to_string(&status).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Write a checkpoint now (also done automatically and on close).
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.checkpoint()).map_err(err)
    }

    /// Make the file as small as what it holds; returns the bytes it lost.
    fn vacuum(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.inner.vacuum()).map_err(err)
    }

    /// Run SQL (see qsql_core::sql); `params` binds $1, $2, ...: None, bool, int, float, str,
    /// bytes (a BLOB) or a sequence of numbers (a vector). Returns the statements' results as
    /// a JSON list; a BLOB comes back as {"$blob": "<base64>"}.
    #[pyo3(signature = (sql, params = None))]
    fn sql(&self, py: Python<'_>, sql: &str, params: Option<Vec<Bound<'_, PyAny>>>) -> PyResult<String> {
        let params: Vec<Value> = params.unwrap_or_default().iter().map(param).collect::<PyResult<_>>()?;
        let rows = py.detach(|| self.inner.sql(sql, &params)).map_err(err)?;
        serde_json::to_string(&rows).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// The text of a live chunk, or None.
    fn chunk_text(&self, chunk_id: &str) -> PyResult<Option<String>> {
        self.inner.chunk_text(chunk_id).map_err(err)
    }

    /// Begin a write transaction. It belongs to the calling thread: statements of other
    /// threads wait for it to end (up to the busy timeout) and never run inside it.
    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.begin()).map_err(err)
    }

    /// Commit durably; returns the commit sequence number.
    fn commit(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.inner.commit()).map_err(err)
    }

    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.inner.rollback()).map_err(err)
    }

    /// Commit a transaction that was opened on the caller's behalf (`with db.transaction()`,
    /// `executemany` outside a transaction): a commit that fails with the transaction left
    /// open (an embedding model it needs failed) takes it back, and the error says so
    /// instead of saying that it is still open.
    fn commit_or_rollback(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.inner.commit_or_rollback("the transaction was rolled back")).map_err(err)
    }

    /// `chunks` is a list of (ordinal, text, float32 vector bytes).
    #[pyo3(signature = (doc_id, version, tenant, acl, attrs_json, chunks))]
    fn put_document<'py>(
        &self,
        doc_id: String,
        version: i64,
        tenant: String,
        acl: Vec<String>,
        attrs_json: &str,
        chunks: Vec<(u32, String, Bound<'py, PyBytes>)>,
    ) -> PyResult<()> {
        let chunks = chunks
            .into_iter()
            .map(|(ordinal, text, v)| Ok(ChunkInput { ordinal, text, vector: floats(v.as_bytes())? }))
            .collect::<PyResult<Vec<_>>>()?;
        let attrs = attrs_from_json(attrs_json)?;
        self.inner.put_document(DocumentInput { doc_id, version, tenant, acl, attrs, chunks }).map_err(err)
    }

    fn delete_document(&self, doc_id: &str) -> PyResult<()> {
        self.inner.delete_document(doc_id).map_err(err)
    }

    fn grant(&self, doc_id: &str, group: &str) -> PyResult<()> {
        self.inner.grant(doc_id, group).map_err(err)
    }

    fn revoke(&self, doc_id: &str, group: &str) -> PyResult<()> {
        self.inner.revoke(doc_id, group).map_err(err)
    }

    fn set_membership(&self, principal: &str, groups: Vec<String>) -> PyResult<()> {
        self.inner.set_membership(principal, &groups).map_err(err)
    }

    /// Returns (hits as (chunk_id, doc_id, version, score, details JSON or None), strategy,
    /// eligible chunk count, estimated recall, plan as JSON). `approx` is a target recall in
    /// (0, 1]; None asks for the exact answer. `channel` "hybrid" fuses lexical and dense with
    /// `fusion` ("linear", "linear:<lexical weight>", "rrf", "rrf:<k>" or "calibrated") over the
    /// top `window` of each.
    #[pyo3(signature = (channel, k, principal = None, text = None, vector = None, filters_json = None, approx = None, fusion = None, window = None))]
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn search(
        &self,
        py: Python<'_>,
        channel: &str,
        k: usize,
        principal: Option<String>,
        text: Option<String>,
        vector: Option<&[u8]>,
        filters_json: Option<&str>,
        approx: Option<f64>,
        fusion: Option<&str>,
        window: Option<usize>,
    ) -> PyResult<(Vec<(String, String, i64, f64, Option<String>)>, String, usize, f64, String)> {
        let q = self.query(channel, k, principal, text, vector, filters_json, approx, fusion, window)?;
        let out = py.detach(|| self.inner.search(&q)).map_err(err)?;
        let plan = serde_json::to_string(&out.plan).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let hits = out
            .hits
            .into_iter()
            .map(|h| {
                let details = h.details.as_ref().map(serde_json::to_string).transpose().map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
                Ok((h.chunk_id, h.doc_id, h.version, h.score, details))
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok((hits, out.strategy, out.eligible, out.estimated_recall, plan))
    }

    /// The first stage that keeps `chunk_id` out of the answer, as JSON. With `approx`, the
    /// answer explains the approximate search, including ANN_MISS.
    #[pyo3(signature = (channel, k, chunk_id, principal = None, text = None, vector = None, filters_json = None, approx = None, fusion = None, window = None))]
    #[allow(clippy::too_many_arguments)]
    fn why_not(
        &self,
        py: Python<'_>,
        channel: &str,
        k: usize,
        chunk_id: &str,
        principal: Option<String>,
        text: Option<String>,
        vector: Option<&[u8]>,
        filters_json: Option<&str>,
        approx: Option<f64>,
        fusion: Option<&str>,
        window: Option<usize>,
    ) -> PyResult<String> {
        let q = self.query(channel, k, principal, text, vector, filters_json, approx, fusion, window)?;
        let answer = py.detach(|| self.inner.why_not(&q, chunk_id)).map_err(err)?;
        serde_json::to_string(&answer).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Verify the approximate index's invariants; raises RuntimeError on a violation.
    fn check(&self) -> PyResult<()> {
        self.inner.check().map_err(err)
    }

    /// (chunk_id, doc_id, version) stored for "base", "lexical" or "dense".
    fn scan(&self, channel: &str) -> PyResult<Vec<(String, String, i64)>> {
        self.inner.scan(channel).map_err(err)
    }

    fn acl_pairs(&self) -> PyResult<Vec<(String, String)>> {
        self.inner.acl_pairs().map_err(err)
    }

    /// Install a fusion profile (JSON with bias, slope and pivot) for calibrated fusion, or
    /// remove it with None.
    #[pyo3(signature = (json = None))]
    fn set_fusion_profile(&self, json: Option<&str>) -> PyResult<()> {
        self.inner.set_fusion_profile(json).map_err(err)
    }

    fn fusion_profile(&self) -> Option<String> {
        self.inner.fusion_profile()
    }

    fn status_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.status()).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

/// Analyze `text` with a named analyzer; raises ValueError for an unknown analyzer.
#[pyfunction]
fn analyze(analyzer: &str, text: &str) -> PyResult<Vec<String>> {
    Ok(qsql_core::Analyzer::by_name(analyzer).map_err(err)?.analyze(text))
}

#[pyfunction]
fn analyzers() -> Vec<&'static str> {
    qsql_core::ANALYZERS.to_vec()
}

/// The memory budget, in bytes, of a database opened without one being named: a gibibyte,
/// or a quarter of the machine's memory where that is less.
#[pyfunction]
fn default_memory_budget() -> usize {
    qsql_core::default_memory_budget()
}

/// A memory budget written as text ("512M", "2G", "268435456", "unlimited"): its bytes, or
/// None for no budget. Raises InvalidError for anything else.
#[pyfunction]
fn parse_memory_budget(text: &str) -> PyResult<Option<usize>> {
    qsql_core::parse_memory_budget(text).map_err(|e| err(Error::Invalid(e)))
}

/// Run the deterministic power-loss simulation (spec AT-1 C2): `rounds` rounds of `crashes`
/// simulated power losses each, against a device that keeps, drops or tears every unsynced
/// write; returns the report as JSON (crash points, outcomes, violations).
#[pyfunction]
#[pyo3(signature = (seed = 1, rounds = 20, crashes = 10))]
fn powercut_simulation(py: Python<'_>, seed: u64, rounds: u64, crashes: u64) -> PyResult<String> {
    let report = py.detach(|| qsql_core::dst::simulate(seed, rounds, crashes));
    serde_json::to_string(&report).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyDatabase>()?;
    m.add_function(wrap_pyfunction!(analyze, m)?)?;
    m.add_function(wrap_pyfunction!(analyzers, m)?)?;
    m.add_function(wrap_pyfunction!(default_memory_budget, m)?)?;
    m.add_function(wrap_pyfunction!(parse_memory_budget, m)?)?;
    m.add_function(wrap_pyfunction!(powercut_simulation, m)?)?;
    let stop = wrap_pyfunction!(_stop_background, m)?;
    m.py().import("atexit")?.call_method1("register", (&stop,))?;
    m.add_function(stop)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add("FORMAT", qsql_core::FORMAT)?;
    Ok(())
}

//! The native half of the Python package: `qsql._native`. `qsql/__init__.py` puts the
//! interface people use on top of it (`qsql.connect`, results as rows) and passes this
//! module's `Database` on as the low-level one, the one the acceptance-test harness drives:
//! there vectors cross the boundary as little-endian float32 bytes, filters and attributes
//! as JSON.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::sync::{Arc, Mutex, Weak};

use pyo3::exceptions::{PyConnectionError, PyRuntimeError, PyTimeoutError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use qsql_core::sql::{Accumulator, Aggregate, AggregateFn, CollationFn, ScalarFn};
use qsql_core::store::io::{FileIo, Io, MemIo};
use qsql_core::{acting_as, AttrType, AttrValue, Channel, ChunkInput, Database, DocumentInput, EmbedError, Embedder, Error, Fusion, HttpEmbedder, HttpOptions, Options, Query, Schema, StatsScope, Trust, Value};

/// An engine error as the exception of `qsql._errors` that says what kind it is. Each of
/// those is also the built-in exception this module raised before the package had its own
/// (ValueError, or RuntimeError for the file's troubles), so old `except` clauses still hold.
fn err(e: Error) -> PyErr {
    // a collation that raised fails the statement with what it raised, as in sqlite3
    if let Some(raised) = COLLATION_RAISED.with(|r| r.borrow_mut().take()) {
        return raised;
    }
    let (class, file) = match &e {
        Error::Busy(_) => ("BusyError", false),
        Error::NoTransaction | Error::TransactionActive => ("TransactionError", false),
        Error::Storage(_) => ("StorageError", true),
        Error::Corrupt(..) => ("CorruptError", true),
        // also an InvalidError, which a violated constraint was before
        Error::Constraint(_) => ("IntegrityError", false),
        Error::Interrupted => ("InterruptedStatementError", false),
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

thread_local! {
    /// What a collation raised in the statement this thread runs (`create_collation`).
    static COLLATION_RAISED: RefCell<Option<PyErr>> = const { RefCell::new(None) };
}

/// A Python class as sqlite3 runs it for an aggregate: an instance for each group, made at
/// its first row; `step(*args)` for each row, `finalize()` for the result; `value()` and
/// `inverse(*args)` over a window.
struct PyAggregate {
    class: Arc<Py<PyAny>>,
    window: bool,
}

struct PyGroup {
    class: Arc<Py<PyAny>>,
    instance: Option<Py<PyAny>>,
}

impl Aggregate for PyAggregate {
    fn start(&self) -> Box<dyn Accumulator> {
        Box::new(PyGroup { class: self.class.clone(), instance: None })
    }

    fn window(&self) -> bool {
        self.window
    }
}

impl PyGroup {
    /// Call the instance's `method`, made first if there is none; what it returns is the
    /// result when `gives`. The texts of the failures are sqlite3's.
    fn call(&mut self, method: &str, args: &[Value], gives: bool) -> qsql_core::Result<Value> {
        // (the engine reports it as "sql: name(): " and the error's text; Constraint is the
        // error whose text is the message alone)
        let raised = |m: &str, e: PyErr| Error::Constraint(format!("user-defined aggregate's '{m}' method raised error: {e}"));
        Python::attach(|py| {
            let instance = match &self.instance {
                Some(i) => i.bind(py).clone(),
                None => {
                    let i = self.class.bind(py).call0().map_err(|e| raised("__init__", e))?;
                    self.instance = Some(i.clone().unbind());
                    i
                }
            };
            let Ok(m) = instance.getattr(method) else { return Err(Error::Constraint(format!("user-defined aggregate's '{method}' method not defined"))) };
            let args = args.iter().map(|v| sqlite_value(py, v)).collect::<PyResult<Vec<_>>>().and_then(|a| PyTuple::new(py, a)).map_err(|e| raised(method, e))?;
            let out = m.call1(args).map_err(|e| raised(method, e))?;
            if gives {
                param(&out).map_err(|e| raised(method, e))
            } else {
                Ok(Value::Null)
            }
        })
    }
}

impl Accumulator for PyGroup {
    fn step(&mut self, args: &[Value]) -> qsql_core::Result<()> {
        self.call("step", args, false).map(drop)
    }

    fn inverse(&mut self, args: &[Value]) -> qsql_core::Result<()> {
        self.call("inverse", args, false).map(drop)
    }

    fn value(&mut self) -> qsql_core::Result<Value> {
        self.call("value", &[], true)
    }

    fn finish(&mut self) -> qsql_core::Result<Value> {
        // (a group without rows has no instance and is NULL, as in sqlite3)
        if self.instance.is_none() {
            return Ok(Value::Null);
        }
        self.call("finalize", &[], true)
    }
}

/// The order a Python collation's answer says: the sign of an int, equal for anything else
/// (as sqlite3 takes it).
fn order_of(out: &Bound<'_, PyAny>) -> Ordering {
    if !out.is_instance_of::<PyInt>() {
        return Ordering::Equal;
    }
    if out.lt(0).unwrap_or(false) {
        Ordering::Less
    } else if out.gt(0).unwrap_or(false) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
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

/// A SQL value as Python's sqlite3 module gives it, for `qsql.dbapi2`: a BOOLEAN as 0 or 1
/// and JSON as its text, which is how SQLite has them; the rest as `value_to_py`.
fn sqlite_value(py: Python<'_>, v: &Value) -> PyResult<Py<PyAny>> {
    match v {
        Value::Bool(b) => Ok((*b as i64).into_pyobject(py)?.into_any().unbind()),
        Value::Json(j) => Ok(PyString::new(py, &j.to_string()).into_any().unbind()),
        v => value_to_py(py, v),
    }
}

/// An open file's I/O error as the engine reports it: a file another opener holds is busy.
fn io_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        Error::Busy(e.to_string())
    } else {
        Error::Storage(e.to_string())
    }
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
    // (what nearly every value is, told by its type alone; a subclass is found below)
    if v.is_exact_instance_of::<PyInt>() {
        return Ok(Value::Int(v.extract()?));
    }
    if v.is_exact_instance_of::<PyString>() {
        return Ok(Value::Text(v.extract()?));
    }
    if v.is_exact_instance_of::<PyFloat>() {
        return Ok(Value::Float(v.extract()?));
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

/// The same for what sqlite3 binds without asking an adapter: exactly None, an int, a float,
/// a str or bytes, and no subclass of them (bool is one of int).
fn plain_param(v: &Bound<'_, PyAny>) -> PyResult<Option<Value>> {
    Ok(Some(if v.is_none() {
        Value::Null
    } else if v.is_exact_instance_of::<PyInt>() {
        Value::Int(v.extract()?)
    } else if v.is_exact_instance_of::<PyString>() {
        Value::Text(v.extract()?)
    } else if v.is_exact_instance_of::<PyFloat>() {
        Value::Float(v.extract()?)
    } else if let Ok(b) = v.cast_exact::<PyBytes>() {
        Value::Blob(b.as_bytes().to_vec())
    } else {
        return Ok(None);
    }))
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
    /// `memory` makes a database that lives in memory only and is gone when it is closed;
    /// `path` then only names it.
    #[staticmethod]
    #[pyo3(signature = (path, dim, attrs, analyzer = "zh_tw", stats_scope = "tenant", memory_budget = None, checkpoint_bytes = None, manual_embedding = false, busy_timeout = None, keep_free_pages = false, memory = false))]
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
        memory: bool,
    ) -> PyResult<Self> {
        let attrs = attrs
            .into_iter()
            .map(|(name, kind)| Ok((name, AttrType::parse(&kind).map_err(err)?)))
            .collect::<PyResult<Vec<_>>>()?;
        let schema = Schema { dim, attrs, analyzer: analyzer.to_string(), stats_scope: StatsScope::parse(stats_scope).map_err(err)? };
        let io: Option<Arc<dyn Io>> = if memory { Some(Arc::new(MemIo::new())) } else { None };
        let options = Options { memory_budget, checkpoint_bytes, io, manual_embedding, busy_timeout: seconds(busy_timeout)?, keep_free_pages, ..Options::default() };
        Ok(track(Database::create_with(path, schema, options).map_err(err)?))
    }

    /// Open a database file. `busy_timeout` (seconds, default 5) is how long a statement
    /// waits for the write transaction of another thread before it fails as busy.
    /// `read_only` opens it to be read only: nothing is ever written to the file, every
    /// transaction is refused, and other openers that only read may have it open too (a
    /// writer may not, in this process or another).
    #[staticmethod]
    #[pyo3(signature = (path, memory_budget = None, checkpoint_bytes = None, manual_embedding = false, busy_timeout = None, keep_free_pages = false, read_only = false))]
    #[allow(clippy::too_many_arguments)]
    fn open(py: Python<'_>, path: &str, memory_budget: Option<usize>, checkpoint_bytes: Option<u64>, manual_embedding: bool, busy_timeout: Option<f64>, keep_free_pages: bool, read_only: bool) -> PyResult<Self> {
        let mut options = Options { memory_budget, checkpoint_bytes, io: None, manual_embedding, busy_timeout: seconds(busy_timeout)?, keep_free_pages, ..Options::default() };
        if read_only {
            let io = FileIo::open_read_only(std::path::Path::new(path)).map_err(|e| err(io_error(e)))?;
            options.io = Some(Arc::new(io));
            options.read_only = true;
        }
        Ok(track(py.detach(|| Database::open_with(path, options)).map_err(err)?))
    }

    /// Open a copy of a database that `image()` or `backup()` made, in memory: nothing of
    /// it reaches a disk, and it is gone when it is closed.
    #[staticmethod]
    #[pyo3(signature = (image, memory_budget = None, manual_embedding = false, busy_timeout = None))]
    fn open_image(py: Python<'_>, image: &[u8], memory_budget: Option<usize>, manual_embedding: bool, busy_timeout: Option<f64>) -> PyResult<Self> {
        let io: Arc<dyn Io> = Arc::new(MemIo::from_image(image.to_vec()));
        let options = Options { memory_budget, io: Some(io), manual_embedding, busy_timeout: seconds(busy_timeout)?, ..Options::default() };
        Ok(track(py.detach(|| Database::open_with(":memory:", options)).map_err(err)?))
    }

    /// Whether the database was opened to be read only.
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    /// Write a copy of the database, as of its latest commit, to a new file at `path` (which
    /// must not exist), durably; returns its length. Other threads go on reading while it is
    /// written, and their commits wait for it. The copy opens like the database itself.
    fn backup(&self, py: Python<'_>, path: &str) -> PyResult<u64> {
        py.detach(|| {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(io_error)?;
            let n = self.inner.backup(&mut file)?;
            file.sync_all().map_err(io_error)?;
            Ok(n)
        })
        .map_err(err)
    }

    /// The same copy as bytes (see `backup`, `open_image`).
    fn image(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        let mut out = Vec::new();
        py.detach(|| self.inner.backup(&mut out)).map_err(err)?;
        Ok(PyBytes::new(py, &out).unbind())
    }

    /// Run SQL for `qsql.dbapi2`, as one connection of that interface (`Session`), from
    /// whatever thread it is used: the transaction, the settings and the counters are the
    /// connection's, as in SQLite. Parameters as for `execute`. Returns per statement
    /// (columns, rows, rows changed, last row id, declared types of the columns), the values
    /// as Python's sqlite3 module gives them (see `sqlite_value`).
    #[allow(clippy::type_complexity)]
    fn run(&self, py: Python<'_>, sql: &str, params: Vec<Bound<'_, PyAny>>, session: &PySession) -> PyResult<Vec<(Vec<String>, Py<PyList>, Option<u64>, Option<i64>, Option<Vec<Option<String>>>)>> {
        let params: Vec<Value> = params.iter().map(param).collect::<PyResult<_>>()?;
        let results = py.detach(|| acting_as(session.owner, || self.inner.sql_in(&session.inner, sql, &params))).map_err(err)?;
        let mut out = Vec::with_capacity(results.len());
        for r in results {
            let rows = PyList::empty(py);
            for row in &r.rows {
                let values = row.iter().map(|v| sqlite_value(py, v)).collect::<PyResult<Vec<_>>>()?;
                rows.append(PyTuple::new(py, values)?)?;
            }
            out.push((r.columns, rows.unbind(), r.changes, r.last_rowid, r.decltypes));
        }
        Ok(out)
    }

    /// The statement `sql` for many rows of parameters (see `Many`): of the connection
    /// `session` (then a row that is no list or tuple of `count` None, int, float, str and
    /// bytes goes through `bind`, which returns such a list), or of the calling thread, where
    /// a list or tuple is taken as `execute` takes its parameters.
    #[pyo3(signature = (sql, bind, session = None, count = None))]
    fn many(&self, sql: String, bind: Py<PyAny>, session: Option<Py<PySession>>, count: Option<usize>) -> PyMany {
        PyMany { db: self.inner.clone(), sql, bind, session, count, gathered: Mutex::default() }
    }

    /// Whether the transaction owner `owner` (see `run`) has a write transaction open.
    fn in_transaction_as(&self, owner: u64) -> bool {
        acting_as(owner, || self.inner.in_transaction())
    }

    /// Begin a write transaction for the owner `owner` (see `run`).
    fn begin_as(&self, py: Python<'_>, owner: u64) -> PyResult<()> {
        py.detach(|| acting_as(owner, || self.inner.begin())).map_err(err)
    }

    /// Commit the transaction of the owner `owner` (see `run`).
    fn commit_as(&self, py: Python<'_>, owner: u64) -> PyResult<u64> {
        py.detach(|| acting_as(owner, || self.inner.commit())).map_err(err)
    }

    /// Take back the transaction of the owner `owner` (see `run`).
    fn rollback_as(&self, py: Python<'_>, owner: u64) -> PyResult<()> {
        py.detach(|| acting_as(owner, || self.inner.rollback())).map_err(err)
    }

    /// Make the Python function `func` the SQL function `name` taking `nargs` arguments
    /// (-1: any number), or remove it with None. It gets its arguments as `run` gives values
    /// and returns one value as a parameter is given; what it raises fails the statement.
    #[pyo3(signature = (name, nargs, func))]
    fn create_function(&self, py: Python<'_>, name: &str, nargs: i64, func: Option<Py<PyAny>>) -> PyResult<()> {
        let nargs = usize::try_from(nargs).ok();
        let f = func.map(|func| -> ScalarFn {
            Arc::new(move |args: &[Value]| {
                Python::attach(|py| {
                    let args = args.iter().map(|v| sqlite_value(py, v)).collect::<PyResult<Vec<_>>>()?;
                    param(&func.bind(py).call1(PyTuple::new(py, args)?)?)
                })
                .map_err(|e| Error::Invalid(format!("user-defined function raised exception: {e}")))
            })
        });
        py.detach(|| self.inner.create_function(name, nargs, f)).map_err(err)
    }

    /// Make the Python class `aggregate_class` the SQL aggregate `name` taking `nargs`
    /// arguments (-1: any number), or remove it with None. It runs as sqlite3 runs one: an
    /// instance for each group, made at its first row (a group without rows is NULL, with no
    /// instance), `step(*args)` for each row and `finalize()` for the result. With `window`
    /// also `value()` (the result so far) and `inverse(*args)` (take back a row), and it can
    /// run over a window (`... OVER (...)`). What a method raises fails the statement.
    #[pyo3(signature = (name, nargs, aggregate_class, window = false))]
    fn create_aggregate(&self, py: Python<'_>, name: &str, nargs: i64, aggregate_class: Option<Py<PyAny>>, window: bool) -> PyResult<()> {
        let nargs = usize::try_from(nargs).ok();
        let f = aggregate_class.map(|class| Arc::new(PyAggregate { class: Arc::new(class), window }) as AggregateFn);
        py.detach(|| self.inner.create_aggregate(name, nargs, f)).map_err(err)
    }

    /// Make the Python function `func(a, b)` the collation `name` (`... COLLATE name`), or
    /// remove it with None: it returns a negative int when the text `a` comes before `b`, 0
    /// when they are equal, a positive one when it comes after (anything else counts as 0).
    /// What it raises is raised by the statement that compared by it.
    #[pyo3(signature = (name, func))]
    fn create_collation(&self, py: Python<'_>, name: &str, func: Option<Py<PyAny>>) -> PyResult<()> {
        let f = func.map(|func| -> CollationFn {
            Arc::new(move |a: &str, b: &str| {
                Python::attach(|py| match func.bind(py).call1((a, b)) {
                    Ok(out) => Ok(order_of(&out)),
                    Err(e) => {
                        let message = format!("user-defined collation raised exception: {e}");
                        COLLATION_RAISED.with(|r| {
                            r.borrow_mut().get_or_insert(e);
                        });
                        Err(Error::Constraint(message))
                    }
                })
            })
        });
        py.detach(|| self.inner.create_collation(name, f)).map_err(err)
    }

    /// Stop the statements that run now on this database (those of `execute`, from any
    /// thread): each raises `InterruptedStatementError` and writes nothing.
    fn interrupt(&self) {
        self.inner.interrupt();
    }

    /// Whether the calling thread has a write transaction open.
    fn in_transaction(&self) -> bool {
        self.inner.in_transaction()
    }

    /// Run SQL and return each statement's result as a tuple (columns, rows, strategy, plan,
    /// eligible, estimated_recall, fallback, changes, last_rowid): the rows are tuples of
    /// Python values (NULL as None, a BLOB as bytes, a vector as a list of floats, JSON as
    /// dicts and lists); the next five describe the statement's `retrieve()`, and are None
    /// without one (fallback also when the retrieval was answered in full); the last two are
    /// the rows an INSERT, UPDATE or DELETE changed and the row id of the last row an INSERT
    /// added, None for other statements. Parameters as for `sql`, written `?` or
    /// `$1, $2, ...` in the text.
    #[pyo3(signature = (sql, params = None))]
    #[allow(clippy::type_complexity)]
    fn execute(&self, py: Python<'_>, sql: &str, params: Option<Vec<Bound<'_, PyAny>>>) -> PyResult<Vec<(Vec<String>, Py<PyList>, Option<String>, Py<PyAny>, Option<usize>, Option<f64>, Option<String>, Option<u64>, Option<i64>)>> {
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
            out.push((r.columns, rows.unbind(), r.strategy, plan, r.eligible, r.estimated_recall, r.fallback, r.changes, r.last_rowid));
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

/// The parameters of a SQL text: (the names of `:a`, `@a` and `$a` in the order their values
/// are given, empty for `?` and `$1`; how many values it takes).
#[pyfunction]
fn parameters(sql: &str) -> PyResult<(Vec<String>, usize)> {
    let p = qsql_core::sql::parameters(sql).map_err(err)?;
    let named = p.names.iter().any(|n| !n.is_empty());
    Ok((if named { p.names } else { Vec::new() }, p.count))
}

/// One connection as SQL sees it: whose its transaction is, its settings (`PRAGMA
/// foreign_keys`, off at first as in SQLite) and its counters.
#[pyclass(name = "Session", frozen)]
struct PySession {
    owner: u64,
    inner: qsql_core::sql::Session,
}

#[pymethods]
impl PySession {
    #[new]
    #[pyo3(signature = (owner, foreign_keys = false, decltypes = false))]
    fn new(owner: u64, foreign_keys: bool, decltypes: bool) -> Self {
        let inner = qsql_core::sql::Session::new(foreign_keys);
        inner.set_decltypes(decltypes);
        PySession { owner, inner }
    }

    #[getter]
    fn total_changes(&self) -> i64 {
        self.inner.total_changes()
    }

    #[getter]
    fn last_insert_rowid(&self) -> i64 {
        self.inner.last_insert_rowid()
    }

    /// Stop the statements this connection runs now; any thread may ask for it.
    fn interrupt(&self) {
        self.inner.interrupt();
    }

    /// Call `ask()` about every `rows` rows a statement reads, and stop the statement when
    /// that returns anything true (as sqlite3's progress handler); None ends it.
    #[pyo3(signature = (rows, ask))]
    fn watch(&self, rows: u32, ask: Option<Py<PyAny>>) {
        self.inner.watch(
            rows,
            ask.map(|ask| -> qsql_core::sql::Watcher {
                // (one that raises stops the statement too)
                Arc::new(move || Python::attach(|py| ask.bind(py).call0().and_then(|v| v.is_truthy()).is_ok_and(|stop| !stop)))
            }),
        );
    }
}

/// Whether a SQL text holds a statement that writes or touches the write transaction.
#[pyfunction]
fn writes(sql: &str) -> PyResult<bool> {
    qsql_core::sql::writes(sql).map_err(err)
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

/// One statement that runs once for each of many rows of parameters. They are gathered and
/// run some hundred at a time, which takes a fraction of the time they take one by one;
/// whoever wants to see what they did calls `flush` first.
#[pyclass(name = "Many", frozen)]
struct PyMany {
    db: Arc<Database>,
    sql: String,
    bind: Py<PyAny>,
    session: Option<Py<PySession>>,
    count: Option<usize>,
    // (never held while the statement runs: another thread may ask meanwhile)
    gathered: Mutex<Gathered>,
}

#[derive(Default)]
struct Gathered {
    rows: Vec<Vec<Value>>,
    bytes: usize,
    changed: u64,
}

/// So many rows, or so many bytes of long values, are run together.
const TOGETHER: (usize, usize) = (500, 1 << 20);

impl PyMany {
    fn row(&self, row: &Bound<'_, PyAny>) -> PyResult<Vec<Value>> {
        fn all<'py>(items: impl ExactSizeIterator<Item = Bound<'py, PyAny>>, plain: bool) -> PyResult<Option<Vec<Value>>> {
            let mut out = Vec::with_capacity(items.len());
            for v in items {
                out.push(match plain {
                    true => match plain_param(&v)? {
                        Some(v) => v,
                        None => return Ok(None),
                    },
                    false => param(&v)?,
                });
            }
            Ok(Some(out))
        }
        let plain = self.session.is_some();
        let fits = |n: usize| !plain || Some(n) == self.count;
        let values = if let Ok(t) = row.cast_exact::<PyTuple>() {
            if fits(t.len()) { all(t.iter(), plain)? } else { None }
        } else if let Ok(l) = row.cast_exact::<PyList>() {
            if fits(l.len()) { all(l.iter(), plain)? } else { None }
        } else {
            None
        };
        match values {
            Some(v) => Ok(v),
            None => self.bind.bind(row.py()).call1((row,))?.extract::<Vec<Bound<'_, PyAny>>>()?.iter().map(param).collect(),
        }
    }
}

#[pymethods]
impl PyMany {
    /// Run the statement for every row of `rows`, and return the rows that were changed. What
    /// is wrong with a row (or with getting it) is raised when the rows before it have run.
    fn extend(&self, py: Python<'_>, rows: &Bound<'_, PyAny>) -> PyResult<u64> {
        for row in rows.try_iter()? {
            let values = match row.and_then(|r| self.row(&r)) {
                Ok(v) => v,
                Err(e) => {
                    self.flush(py)?;
                    return Err(e);
                }
            };
            let full = {
                let mut g = self.gathered.lock().unwrap();
                g.bytes += values.iter().map(long).sum::<usize>();
                g.rows.push(values);
                g.rows.len() >= TOGETHER.0 || g.bytes >= TOGETHER.1
            };
            if full {
                self.flush(py)?;
            }
        }
        self.flush(py)
    }

    /// Run what is gathered. Returns the rows all runs so far have changed.
    fn flush(&self, py: Python<'_>) -> PyResult<u64> {
        let rows = {
            let mut g = self.gathered.lock().unwrap();
            g.bytes = 0;
            std::mem::take(&mut g.rows)
        };
        let mut changed = 0;
        if !rows.is_empty() {
            let session = self.session.as_ref().map(|s| s.get());
            changed = py
                .detach(|| match session {
                    Some(s) => acting_as(s.owner, || self.db.sql_many(Some(&s.inner), &self.sql, &rows)),
                    None => self.db.sql_many(None, &self.sql, &rows),
                })
                .map_err(err)?;
        }
        let mut g = self.gathered.lock().unwrap();
        g.changed += changed;
        Ok(g.changed)
    }
}

/// The bytes a value takes outside its row.
fn long(v: &Value) -> usize {
    match v {
        Value::Text(t) => t.len(),
        Value::Blob(b) => b.len(),
        Value::Vector(v) => 4 * v.len(),
        _ => 0,
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyDatabase>()?;
    m.add_class::<PySession>()?;
    m.add_class::<PyMany>()?;
    m.add_function(wrap_pyfunction!(analyze, m)?)?;
    m.add_function(wrap_pyfunction!(analyzers, m)?)?;
    m.add_function(wrap_pyfunction!(parameters, m)?)?;
    m.add_function(wrap_pyfunction!(writes, m)?)?;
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

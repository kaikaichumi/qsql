//! Retrieval indexes over tables (E8): what the engine derives from a row.
//!
//! `CREATE RETRIEVAL INDEX ... ON table (text columns)` makes every row of the table a
//! document of the index's own space (see `state::Space`): its text is cut into chunks, the
//! chunks are analyzed into postings, and each chunk gets a vector from a column of the row or
//! from a registered embedding model. All of it is derived when the transaction that wrote the
//! row commits and is logged with it, so a search never sees a row without its chunks or
//! chunks of a row that is gone, and a replay of the log or a replica needs no model.

use std::ops::Range;
use std::path::PathBuf;
use std::time::Duration;

use crate::dict;
use crate::error::{Error, Result};
use crate::model::AttrValue;
use crate::table::{RetrievalDef, TableDef};
use crate::value::{encode_keys, key_int, Type, Value};

/// An embedding model the host registered under a name.
pub trait Embedder: Send + Sync {
    /// The length of every vector it returns.
    fn dim(&self) -> usize;
    /// One vector per text. `query` tells models that embed questions and passages
    /// differently which of the two the texts are.
    fn embed(&self, texts: &[String], query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError>;
}

/// Why a model did not embed what it was given. A message alone (`"...".into()`) is a
/// failure of which nothing more is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedError {
    pub message: String,
    /// The model gave no answer at all, whatever the texts were: it was not reached, it took
    /// too long, it is overloaded or it limits the rate. Texts that failed this way keep
    /// waiting and are never marked as failed, the texts after them are not tried, and a
    /// query does not ask the model again for a moment (see `Core::embed_query`).
    pub unavailable: bool,
}

impl EmbedError {
    /// The model gave no answer at all (see `unavailable`).
    pub fn unavailable(message: impl Into<String>) -> Self {
        EmbedError { message: message.into(), unavailable: true }
    }
}

impl From<String> for EmbedError {
    fn from(message: String) -> Self {
        EmbedError { message, unavailable: false }
    }
}

impl From<&str> for EmbedError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Call the model and check what it returned.
pub fn embed_checked(e: &dyn Embedder, dim: usize, texts: &[String], query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
    Ok(check_vectors(e.embed(texts, query)?, texts.len(), dim)?)
}

/// What a model returned for `n` texts, if it can be used: one vector of `dim` finite
/// numbers per text. A model that answers otherwise is set up wrongly, which no retry mends.
pub fn check_vectors(out: Vec<Vec<f32>>, n: usize, dim: usize) -> std::result::Result<Vec<Vec<f32>>, String> {
    if out.len() != n {
        return Err(format!("returned {} vectors for {n} texts", out.len()));
    }
    for v in &out {
        if v.len() != dim {
            return Err(format!("returned a vector of {} dimensions, the index has {dim}", v.len()));
        }
        if v.iter().any(|x| !x.is_finite()) {
            return Err("returned a vector with NaN or infinity".into());
        }
    }
    Ok(out)
}

/// Whose word an https endpoint's certificate is taken on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Trust {
    /// The certificate authorities the operating system trusts, with whatever its
    /// administrator added (a company's own authority, an inspecting proxy's). On Linux that
    /// is the system's CA bundle; `SSL_CERT_FILE` names another.
    #[default]
    System,
    /// The authorities compiled into this library (Mozilla's list): for a machine without a
    /// CA bundle, a minimal container.
    Bundled,
    /// The authorities in this PEM file and no others: a model server whose certificate
    /// comes from a private authority, or is its own.
    File(PathBuf),
}

impl Trust {
    /// "system", "bundled", or the path of a PEM file.
    pub fn parse(s: &str) -> Trust {
        match s {
            "" | "system" => Trust::System,
            "bundled" => Trust::Bundled,
            path => Trust::File(PathBuf::from(path)),
        }
    }
}

/// What `HttpEmbedder` sends and whom it trusts.
#[derive(Clone, Debug, Default)]
pub struct HttpOptions {
    /// Sent as `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
    /// More request headers: `api-key` for a service that wants its key there, an
    /// organization, a deployment.
    pub headers: Vec<(String, String)>,
    pub trust: Trust,
    /// For one call, the connection included (default 120 seconds).
    pub timeout: Option<Duration>,
    /// For the call that embeds a query's text (default 10 seconds, or `timeout` when that
    /// is shorter): someone waits for a query, and one answered late is answered from the
    /// text alone (see `Core::embed_query`), while a batch of 64 passages may take its time.
    pub query_timeout: Option<Duration>,
}

/// An answer that says the model cannot answer now, whatever it was sent: too slow (408),
/// rate limited (429), or a gateway without the model behind it (502, 503, 504). Not 500:
/// some model servers answer that to a text they cannot take (one longer than the context).
fn unavailable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 502 | 503 | 504)
}

/// An embedding model behind an HTTP endpoint that answers like the OpenAI embeddings API:
/// `POST url {"model": ..., "input": [texts]}` gives `{"data": [{"index", "embedding"}]}`
/// (`{"embeddings": [[...]]}` is understood too). Local model servers (Ollama, llama.cpp,
/// text-embeddings-inference, vLLM, Infinity) speak it over http; hosted ones over https,
/// which this client does since E13 (rustls; the `tls` feature, on by default).
///
/// Connections are kept and used again, so a call to a hosted model does not pay a TLS
/// handshake each time. A proxy named by `HTTPS_PROXY`, `HTTP_PROXY` or `ALL_PROXY` is used
/// (`NO_PROXY` lists exceptions), except for an endpoint on this machine: a local model
/// server is never reached through a proxy.
pub struct HttpEmbedder {
    url: String,
    /// The endpoint in messages.
    at: String,
    model: String,
    dim: usize,
    headers: Vec<(String, String)>,
    agent: ureq::Agent,
    timeout: Duration,
    query_timeout: Duration,
}

/// More than any answer holds: 64 texts of 4,096 dimensions are about 3 MB of JSON.
const MAX_ANSWER: u64 = 256 << 20;

impl HttpEmbedder {
    /// `key`, when given, is sent as a bearer token.
    pub fn new(url: &str, model: &str, dim: usize, key: Option<String>) -> Result<Self> {
        Self::with_options(url, model, dim, HttpOptions { api_key: key, ..HttpOptions::default() })
    }

    pub fn with_options(url: &str, model: &str, dim: usize, options: HttpOptions) -> Result<Self> {
        let bad = |why: &str| Error::Invalid(format!("embedding endpoint {url:?}: {why}"));
        let uri: ureq::http::Uri = url.parse().map_err(|_| bad("not a URL"))?;
        let https = match uri.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => return Err(bad("the URL must begin with http:// or https://")),
        };
        if https && !cfg!(feature = "tls") {
            return Err(bad("this build of the engine has no TLS (its `tls` feature is off): only http:// endpoints work"));
        }
        let host = uri.host().filter(|h| !h.is_empty()).ok_or_else(|| bad("no host"))?;
        if dim == 0 {
            return Err(bad("the dimension must be positive"));
        }
        let mut headers = Vec::new();
        if let Some(k) = &options.api_key {
            headers.push(("Authorization".to_string(), format!("Bearer {k}")));
        }
        headers.extend(options.headers.iter().cloned());
        for (k, v) in &headers {
            if ureq::http::HeaderName::from_bytes(k.as_bytes()).is_err() || ureq::http::HeaderValue::from_str(v).is_err() {
                return Err(bad(&format!("{k:?} cannot be sent as a request header (its name or its value)")));
            }
        }
        // a model server on this machine is not behind the proxy that leads out of it
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let local = bare.eq_ignore_ascii_case("localhost") || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
        let query_timeout = options.query_timeout.unwrap_or(Duration::from_secs(10).min(timeout));
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(timeout))
            .user_agent(concat!("qsql/", env!("CARGO_PKG_VERSION")))
            .proxy(if local { None } else { ureq::Proxy::try_from_env() });
        #[cfg(feature = "tls")]
        let config = {
            use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig};
            let roots = match &options.trust {
                Trust::System => RootCerts::PlatformVerifier,
                Trust::Bundled => RootCerts::WebPki,
                Trust::File(path) => {
                    let pem = std::fs::read(path).map_err(|e| bad(&format!("the CA file {}: {e}", path.display())))?;
                    let certs: Vec<Certificate<'static>> = ureq::tls::parse_pem(&pem)
                        .filter_map(|item| match item {
                            Ok(PemItem::Certificate(c)) => Some(c),
                            _ => None,
                        })
                        .collect();
                    if certs.is_empty() {
                        return Err(bad(&format!("the CA file {} holds no certificate in PEM form", path.display())));
                    }
                    RootCerts::new_with_certs(&certs)
                }
            };
            config.tls_config(TlsConfig::builder().root_certs(roots).build())
        };
        let at = match uri.port_u16() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        Ok(HttpEmbedder { url: url.to_string(), at, model: model.to_string(), dim, headers, agent: config.build().new_agent(), timeout, query_timeout })
    }

    /// No answer (nothing listening, no route, a certificate not believed, the time used up)
    /// and the answers of `unavailable_status` say nothing about the texts that were sent.
    fn post(&self, body: &[u8], within: Duration) -> std::result::Result<Vec<u8>, EmbedError> {
        use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
        let mut closed = String::new();
        // a kept connection that the server has closed since fails at its first use: the
        // request is sent once more, on a new one (embedding a text twice does no harm)
        for attempt in 0..2 {
            let mut request = self.agent.post(&self.url).config().timeout_global(Some(within)).build().header("Content-Type", "application/json").header("Accept", "application/json");
            for (k, v) in &self.headers {
                request = request.header(k.as_str(), v.as_str());
            }
            match request.send(body) {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let answer = response.body_mut().with_config().limit(MAX_ANSWER).read_to_vec().map_err(|e| EmbedError::unavailable(format!("{}: {e}", self.at)))?;
                    if status != 200 {
                        let text: String = String::from_utf8_lossy(&answer).chars().take(200).collect();
                        return Err(EmbedError { message: format!("{}: HTTP {status}: {text}", self.at), unavailable: unavailable_status(status) });
                    }
                    return Ok(answer);
                }
                Err(ureq::Error::Io(e)) if attempt == 0 && matches!(e.kind(), BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof) => closed = e.to_string(),
                Err(e) => return Err(EmbedError::unavailable(format!("{}: {e}", self.at))),
            }
        }
        Err(EmbedError::unavailable(format!("{}: {closed}", self.at)))
    }
}

impl Embedder for HttpEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[String], query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        let body = serde_json::json!({ "model": self.model, "input": texts }).to_string();
        let answer = self.post(body.as_bytes(), if query { self.query_timeout } else { self.timeout })?;
        let v: serde_json::Value = serde_json::from_slice(&answer).map_err(|e| format!("the response is not JSON: {e}"))?;
        let vector = |x: &serde_json::Value| -> Option<Vec<f32>> { x.as_array()?.iter().map(|n| n.as_f64().map(|f| f as f32)).collect() };
        let out: Option<Vec<Vec<f32>>> = if let Some(data) = v.get("data").and_then(|d| d.as_array()) {
            let items: Option<Vec<(u64, Vec<f32>)>> = data.iter().enumerate().map(|(i, d)| Some((d.get("index").and_then(|x| x.as_u64()).unwrap_or(i as u64), vector(d.get("embedding")?)?))).collect();
            items.map(|mut items| {
                items.sort_by_key(|x| x.0);
                items.into_iter().map(|x| x.1).collect()
            })
        } else {
            v.get("embeddings").and_then(|e| e.as_array()).and_then(|e| e.iter().map(vector).collect())
        };
        out.ok_or_else(|| "the response has neither data[].embedding nor embeddings[]".into())
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.strip_prefix("0x")?;
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// The kind of name a table's rows get as documents: the integer or the text of a
/// single-column key as it is, anything else as the hexadecimal of the encoded key.
enum Naming {
    Int,
    Text,
    Hex,
}

fn naming(table: &TableDef) -> Naming {
    match table.pk.as_slice() {
        [] => Naming::Int,
        [c] => match table.columns[*c as usize].ty {
            Type::Int => Naming::Int,
            Type::Text => Naming::Text,
            _ => Naming::Hex,
        },
        _ => Naming::Hex,
    }
}

/// The document name of the row stored under `key`.
pub fn doc_name(table: &TableDef, key: &[u8]) -> Result<String> {
    let name = match naming(table) {
        Naming::Int => key_int(key).map(|i| i.to_string()),
        Naming::Text => match crate::value::decode_key_text(key) {
            Some(t) if !t.is_empty() => Some(t),
            Some(_) => return Err(Error::Invalid(format!("table {}: a row whose key is the empty string cannot be in a retrieval index", table.name))),
            None => None,
        },
        Naming::Hex => None,
    }
    .unwrap_or_else(|| hex(key));
    if name.len() > dict::MAX_KEY {
        return Err(Error::Invalid(format!("table {}: a key of {} bytes is too long for a retrieval index (the limit is {})", table.name, name.len(), dict::MAX_KEY)));
    }
    Ok(name)
}

/// The key of the row a document name stands for.
pub fn key_of_name(table: &TableDef, name: &str) -> Option<Vec<u8>> {
    match naming(table) {
        Naming::Int => match name.parse::<i64>() {
            Ok(i) => encode_keys(&[Value::Int(i)]).ok(),
            Err(_) => unhex(name),
        },
        Naming::Text => encode_keys(&[Value::Text(name.to_string())]).ok(),
        Naming::Hex => unhex(name),
    }
}

/// What a row means to a retrieval index, before its text is analyzed and embedded.
pub struct RowDoc {
    pub name: String,
    pub tenant: String,
    pub acl: Vec<String>,
    pub attrs: Vec<AttrValue>,
    /// The text columns joined, and the chunks as places in it.
    pub text: String,
    pub chunks: Vec<Range<usize>>,
    /// The row's own vector, for an index that reads a VECTOR column.
    pub vector: Option<Vec<f32>>,
}

fn groups(def: &RetrievalDef, table: &TableDef, v: &Value) -> Result<Vec<String>> {
    let bad = || Error::Invalid(format!("retrieval index {}: the ACL column {} must hold a JSON array of group names, one group name, or NULL", def.name, table.columns[def.acl.unwrap_or(0) as usize].name));
    let mut out = match v {
        Value::Null => Vec::new(),
        Value::Text(t) if t.is_empty() => Vec::new(),
        Value::Text(t) => vec![t.clone()],
        Value::Json(j) => match &**j {
            serde_json::Value::Array(a) => a.iter().map(|g| g.as_str().map(str::to_string).ok_or_else(bad)).collect::<Result<_>>()?,
            serde_json::Value::Null => Vec::new(),
            serde_json::Value::String(t) => vec![t.clone()],
            _ => return Err(bad()),
        },
        _ => return Err(bad()),
    };
    out.sort();
    out.dedup();
    Ok(out)
}

/// The text an index reads of a row: its text columns, joined by a line break. The index keeps
/// its chunks as places in it (`state::ChunkText::At`), so what this makes of a row is part
/// of the file format.
pub fn row_text(def: &RetrievalDef, table: &TableDef, row: &[Value]) -> Result<String> {
    let mut text = String::new();
    for &c in &def.text {
        match row.get(c as usize).unwrap_or(&Value::Null) {
            Value::Text(t) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            Value::Null => {}
            other => return Err(Error::Invalid(format!("retrieval index {}: column {} holds {}, not text", def.name, table.columns[c as usize].name, other.type_name()))),
        }
    }
    Ok(text)
}

/// The document a row is, for one retrieval index. `row` holds every column of the table.
pub fn row_doc(def: &RetrievalDef, table: &TableDef, key: &[u8], row: &[Value]) -> Result<RowDoc> {
    let name = doc_name(table, key)?;
    let col = |c: u32| row.get(c as usize).unwrap_or(&Value::Null);
    let text = row_text(def, table, row)?;
    let chunks = match def.chunking {
        crate::table::Chunking::Whole => std::iter::once(0..text.len()).collect(),
        crate::table::Chunking::Chars { size, overlap } => split(&text, size as usize, overlap as usize),
    };
    let tenant = match def.tenant.map(col) {
        None | Some(Value::Null) => String::new(),
        Some(Value::Text(t)) => t.clone(),
        Some(Value::Int(i)) => i.to_string(),
        Some(other) => return Err(Error::Invalid(format!("retrieval index {}: the tenant column holds {}", def.name, other.type_name()))),
    };
    let acl = match def.acl {
        Some(c) => groups(def, table, col(c))?,
        None => Vec::new(),
    };
    let mut attrs = Vec::with_capacity(def.filters.len());
    for &c in &def.filters {
        attrs.push(match col(c) {
            Value::Int(i) => AttrValue::Int(*i),
            Value::Bool(b) => AttrValue::Int(*b as i64),
            Value::Text(t) => AttrValue::Text(t.clone()),
            Value::Null => {
                return Err(Error::Invalid(format!(
                    "retrieval index {}: FILTER column {} is NULL in row {name}; a FILTER column needs a value in every row (declare it NOT NULL or give it a DEFAULT)",
                    def.name, table.columns[c as usize].name
                )))
            }
            other => return Err(Error::Invalid(format!("retrieval index {}: FILTER column {} holds {}", def.name, table.columns[c as usize].name, other.type_name()))),
        });
    }
    let vector = match def.vectors {
        crate::table::VectorSource::Column(c) => match col(c) {
            Value::Vector(v) => {
                if v.iter().any(|x| !x.is_finite()) {
                    return Err(Error::Invalid(format!("retrieval index {}: the vector of row {name} contains NaN or infinity", def.name)));
                }
                Some(v.clone())
            }
            Value::Null => None,
            other => return Err(Error::Invalid(format!("retrieval index {}: the vector column holds {}", def.name, other.type_name()))),
        },
        _ => None,
    };
    Ok(RowDoc { name, tenant, acl, attrs, text, chunks, vector })
}

/// Characters after which a chunk may end, best first: a blank line, a line break, the end
/// of a sentence, then any pause or space.
fn break_rank(prev: char, c: char) -> u8 {
    match c {
        '\n' if prev == '\n' => 4,
        '\n' => 3,
        '。' | '！' | '？' | '!' | '?' | '；' | ';' => 2,
        '.' => 2,
        '，' | '、' | ',' | ' ' | '\t' | '：' | ':' | '」' | '）' | ')' => 1,
        _ => 0,
    }
}

/// Cut `text` into chunks of at most `size` characters; each chunk after the first starts
/// with the last `overlap` characters of the one before. A chunk ends at the best break in
/// its second half (see `break_rank`), or at `size` characters when there is none. The same
/// text always gives the same chunks. (Places in the text, from the first byte of a chunk to
/// the one behind its last.)
pub fn split(text: &str, size: usize, overlap: usize) -> Vec<Range<usize>> {
    let size = size.max(1);
    let overlap = overlap.min(size / 2);
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let at = |i: usize| if i < n { chars[i].0 } else { text.len() };
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < n {
        let mut end = (pos + size).min(n);
        if end < n {
            let (mut best, mut best_rank) = (end, 0u8);
            for i in (pos + size / 2).max(pos + 1)..end {
                let prev = if i > 0 { chars[i - 1].1 } else { ' ' };
                let r = break_rank(prev, chars[i].1);
                // the latest of the best kind of break
                if r > 0 && r >= best_rank {
                    best = i + 1;
                    best_rank = r;
                }
            }
            end = best;
        }
        let piece = text[at(pos)..at(end)].trim();
        if !piece.is_empty() {
            // where the blanks around it end
            let from = piece.as_ptr() as usize - text.as_ptr() as usize;
            out.push(from..from + piece.len());
        }
        if end >= n {
            break;
        }
        pos = if end - pos > overlap { end - overlap } else { end };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn split(text: &str, size: usize, overlap: usize) -> Vec<String> {
        super::split(text, size, overlap).into_iter().map(|c| text[c].to_string()).collect()
    }

    #[test]
    fn chunks_cover_the_text_within_the_size_and_prefer_sentence_ends() {
        let text = "第一段說明颱風假的規定。第二句補充停班停課的標準！\n\n第二段談所得稅申報期限，以及延期的條件；最後一句沒有句號";
        for (size, overlap) in [(12, 0), (20, 4), (30, 10), (1000, 50)] {
            let chunks = split(text, size, overlap);
            assert!(!chunks.is_empty());
            assert!(chunks.iter().all(|c| c.chars().count() <= size && !c.is_empty()), "{size}: {chunks:?}");
            // every character of the text is in some chunk, in order
            let mut joined = String::new();
            for c in &chunks {
                let skip = (0..=c.len()).rev().filter(|&k| c.is_char_boundary(k)).find(|&k| joined.ends_with(&c[..k])).unwrap_or(0);
                joined.push_str(&c[skip..]);
            }
            let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            assert_eq!(squash(&joined), squash(text), "size {size} overlap {overlap}");
            assert_eq!(split(text, size, overlap), chunks, "deterministic");
        }
        assert_eq!(split(text, 1000, 0), vec![text.to_string()]);
        let by_sentence = split(text, 30, 0);
        assert!(by_sentence[0].ends_with('！') || by_sentence[0].ends_with('。'), "{by_sentence:?}");
        assert!(split("", 10, 2).is_empty() && split("  \n ", 10, 2).is_empty());
        // overlap repeats the tail of the previous chunk
        let o = split("abcdefghijklmnopqrstuvwxyz", 10, 3);
        assert_eq!(o[0], "abcdefghij");
        assert!(o[1].starts_with("hij"), "{o:?}");
    }

    #[test]
    fn an_http_endpoint_is_an_embedding_model() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // five requests: answered plainly, in chunks with the items out of order, with "not
        // now", with "not this", and not at all
        let server = std::thread::spawn(move || {
            for n in 0..5 {
                let (stream, _) = listener.accept().unwrap();
                let mut r = BufReader::new(stream);
                let (mut length, mut auth) = (0usize, false);
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    let l = line.trim().to_ascii_lowercase();
                    if l.is_empty() {
                        break;
                    }
                    if let Some(v) = l.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    auth |= l == "authorization: bearer secret";
                }
                let mut body = vec![0u8; length];
                r.read_exact(&mut body).unwrap();
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let texts = req["input"].as_array().unwrap();
                assert!(auth && req["model"] == "m1");
                let mut data: Vec<serde_json::Value> = texts.iter().enumerate().map(|(i, t)| serde_json::json!({ "index": i, "embedding": [i as f32, t.as_str().unwrap().chars().count() as f32] })).collect();
                let mut out = r.into_inner();
                match n {
                    0 => {
                        let json = serde_json::json!({ "data": data }).to_string();
                        write!(out, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{json}", json.len()).unwrap();
                    }
                    1 => {
                        data.reverse();
                        let json = serde_json::json!({ "data": data }).to_string();
                        let (a, b) = json.split_at(json.len() / 2);
                        write!(out, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x};ext=1\r\n{b}\r\n0\r\n\r\n", a.len(), b.len()).unwrap();
                    }
                    2 => write!(out, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 7\r\n\r\nloading").unwrap(),
                    3 => write!(out, "HTTP/1.1 400 Bad Request\r\nContent-Length: 8\r\n\r\ntoo long").unwrap(),
                    _ => std::thread::sleep(Duration::from_millis(1500)),
                }
            }
        });
        let url = format!("http://127.0.0.1:{port}/v1/embeddings");
        let e = HttpEmbedder::new(&url, "m1", 2, Some("secret".into())).unwrap();
        let texts = vec!["颱風".to_string(), "所得稅申報".to_string()];
        for _ in 0..2 {
            assert_eq!(embed_checked(&e, 2, &texts, false).unwrap(), vec![vec![0.0, 2.0], vec![1.0, 5.0]]);
        }
        // an answer that says nothing about the texts (the model is loading) ...
        let err = embed_checked(&e, 2, &texts, false).unwrap_err();
        assert!(err.unavailable && err.message.contains("HTTP 503") && err.message.contains("loading"), "{err:?}");
        // ... and one that is about them
        let err = embed_checked(&e, 2, &texts, false).unwrap_err();
        assert!(!err.unavailable && err.message.contains("HTTP 400") && err.message.contains("too long"), "{err:?}");
        // a query's text is not waited for as long as a batch of passages
        let quick = HttpOptions { api_key: Some("secret".into()), query_timeout: Some(Duration::from_millis(300)), ..HttpOptions::default() };
        let quick = HttpEmbedder::with_options(&url, "m1", 2, quick).unwrap();
        let asked = std::time::Instant::now();
        let err = quick.embed(&texts[..1], true).unwrap_err();
        assert!(err.unavailable && asked.elapsed() < Duration::from_millis(1400), "{err:?} after {:?}", asked.elapsed());
        server.join().unwrap();
        let err = embed_checked(&e, 2, &texts, false).unwrap_err();
        assert!(err.unavailable, "nobody listens any more: {err:?}");
        // https is taken where the build has TLS; nothing is contacted until the first text
        assert_eq!(HttpEmbedder::new("https://api.example.com/v1/embeddings", "m", 8, None).is_ok(), cfg!(feature = "tls"));
        for (url, dim) in [("ftp://example.com/x", 8), ("example.com/v1/embeddings", 8), ("http:///v1", 8), ("http://example.com/v1", 0)] {
            assert!(HttpEmbedder::new(url, "m", dim, None).is_err(), "{url} {dim}");
        }
        let options = HttpOptions { headers: vec![("bad header".into(), "x".into())], ..HttpOptions::default() };
        assert!(HttpEmbedder::with_options("http://example.com/v1", "m", 8, options).is_err());
    }

    #[test]
    fn rows_are_named_by_their_key_and_found_again() {
        use crate::table::ColumnDef;
        let col = |name: &str, ty| ColumnDef { name: name.into(), ty, not_null: false, default: None, more: Default::default() };
        let t = |cols: Vec<ColumnDef>, pk: Vec<u32>| TableDef { id: 1, name: "t".into(), columns: cols, pk, indexes: vec![], more: Default::default(), ready: Default::default() };
        let int = t(vec![col("id", Type::Int), col("x", Type::Text)], vec![0]);
        let text = t(vec![col("id", Type::Text)], vec![0]);
        let pair = t(vec![col("a", Type::Int), col("b", Type::Text)], vec![0, 1]);
        let rowid = t(vec![col("x", Type::Text)], vec![]);
        for (def, row, want) in [
            (&int, vec![Value::Int(-42), Value::Null], Some("-42")),
            (&text, vec![Value::Text("法規#12".into())], Some("法規#12")),
            (&pair, vec![Value::Int(7), Value::Text("x".into())], None),
        ] {
            let key = def.key_of(&row).unwrap();
            let name = doc_name(def, &key).unwrap();
            if let Some(w) = want {
                assert_eq!(name, w);
            } else {
                assert!(name.starts_with("0x"), "{name}");
            }
            assert_eq!(key_of_name(def, &name), Some(key));
        }
        let key = crate::table::rowid_key(9);
        assert_eq!(doc_name(&rowid, &key).unwrap(), "9");
        assert_eq!(key_of_name(&rowid, "9"), Some(key));
        assert!(doc_name(&text, &text.key_of(&[Value::Text(String::new())]).unwrap()).is_err());
    }
}

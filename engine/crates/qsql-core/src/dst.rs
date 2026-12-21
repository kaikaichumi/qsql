//! Deterministic power-loss simulation (spec AT-1 C2, on any platform): a random workload of
//! commits, rollbacks, ACL changes and checkpoints against a simulated device that loses,
//! tears or keeps each unsynced write at the crash; after every crash the file is reopened
//! and must hold exactly the acknowledged commits (plus, at most, the one in flight), with
//! every channel, the ACL and the index consistent with them. Since E7 the same transactions
//! also change a table (rows short and long, two indexes, a third index created and dropped
//! along the way), which must come back row for row with its indexes agreeing. Since E8 the
//! table also has two retrieval indexes: a lexical one with a filter and a tenant column that
//! is dropped and created again along the way, and one whose chunks wait for an asynchronous
//! model; after every crash both must hold exactly the chunks of the table's rows. Runs in
//! `cargo test` and from the Python binding for the acceptance harness.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Serialize;

use crate::retrieval::{split, EmbedError, Embedder};
use crate::store::io::{Io, SimIo};
use crate::{AttrType, AttrValue, Channel, ChunkInput, Database, DocumentInput, Options, Query, Result, Schema, StatsScope, Value};

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

const DIM: usize = 8;
const WORDS: usize = 40;

#[derive(Clone, Debug, PartialEq)]
struct ModelDoc {
    version: i64,
    ordinals: Vec<u32>,
}

/// What the database must hold after the acknowledged commits.
#[derive(Clone, Default, Debug, PartialEq)]
struct Model {
    docs: BTreeMap<String, ModelDoc>,
    acl: BTreeMap<String, BTreeSet<String>>,
    members: BTreeMap<String, BTreeSet<String>>,
    /// Table kv: id -> (cat, n, u, body).
    rows: BTreeMap<i64, (String, i64, i64, String)>,
    /// Table pad: id -> body. Rows of some KB and rows of several pages, written by the
    /// megabyte (see `simulate`); no index reads them.
    pad: BTreeMap<i64, String>,
    /// Whether the index kv_n exists.
    extra_index: bool,
    /// Whether the retrieval index kv_ri is dropped at the moment.
    ri_dropped: bool,
}

const KV_RI: &str = "CREATE RETRIEVAL INDEX kv_ri ON kv (body) CHUNK 400 OVERLAP 40 FILTER (n) TENANT cat";
/// The vector of a row of `pad`: six of them fill a page. One row in five has none.
fn pad_vector(id: i64, body: &str) -> Option<Vec<f32>> {
    let seed = body.bytes().fold(id as u64 + 7, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01B3));
    (!seed.is_multiple_of(5)).then(|| (0..600).map(|i| ((seed >> (i % 40)) % 997) as f32 * 0.002 - 1.0).collect())
}

const SETUP: &str = "CREATE TABLE kv (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, u INTEGER, body TEXT); CREATE INDEX kv_cat ON kv (cat, n); CREATE UNIQUE INDEX kv_u ON kv (u);     CREATE TABLE pad (id INTEGER PRIMARY KEY, body TEXT, v VECTOR(600)); CREATE RETRIEVAL INDEX pad_v ON pad (body) VECTOR v; \
    CREATE RETRIEVAL INDEX kv_ri ON kv (body) CHUNK 400 OVERLAP 40 FILTER (n) TENANT cat; \
    CREATE RETRIEVAL INDEX kv_vec ON kv (body) CHUNK 400 OVERLAP 40 EMBED WITH 'dst' DIMENSION 8 ASYNC";

/// The simulation's embedding model: a vector that depends on nothing but the text.
struct DstEmbedder;

fn dst_vector(text: &str) -> Vec<f32> {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in text.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    (0..DIM).map(|i| (splitmix(&mut h.wrapping_add(i as u64)) % 2000) as f32 / 1000.0 - 1.0).collect()
}

impl Embedder for DstEmbedder {
    fn dim(&self) -> usize {
        DIM
    }

    fn embed(&self, texts: &[String], _query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts.iter().map(|t| dst_vector(t)).collect())
    }
}

fn ready(db: Database) -> Database {
    db.register_embedder("dst", Arc::new(DstEmbedder));
    db
}

impl Model {
    fn chunk_ids(&self) -> BTreeSet<String> {
        self.docs.iter().flat_map(|(d, m)| m.ordinals.iter().map(move |&o| format!("{d}#{}#{o}", m.version))).collect()
    }

    fn acl_pairs(&self) -> BTreeSet<(String, String)> {
        self.acl.iter().flat_map(|(d, gs)| gs.iter().map(move |g| (d.clone(), g.clone()))).collect()
    }
}

#[derive(Clone, Debug)]
enum Step {
    Put(DocumentInput),
    Delete(String),
    Grant(String, String),
    Revoke(String, String),
    Members(String, Vec<String>),
    /// Change only the number of a row of kv (a FILTER column of its retrieval index).
    Renumber(i64, i64),
    /// Insert or replace a row of kv, or (None) delete it.
    Row(i64, Option<(String, i64, i64, String)>),
    /// The same for a row of pad.
    Pad(i64, Option<String>),
    /// Create the index kv_n, or drop it if it exists.
    ToggleIndex,
    /// Drop the retrieval index kv_ri, or create it again over the rows there are.
    ToggleRetrieval,
    /// One move in the life of kv_vec's generations, whichever the committed state allows:
    /// start a new one (with the same settings), switch to it once it is built, drop the one
    /// left behind. The rows the index must hold stay what they are throughout.
    Generation,
}

fn apply(model: &mut Model, steps: &[Step]) {
    for s in steps {
        match s {
            Step::Put(d) => {
                model.docs.insert(d.doc_id.clone(), ModelDoc { version: d.version, ordinals: d.chunks.iter().map(|c| c.ordinal).collect() });
                let acl: BTreeSet<String> = d.acl.iter().cloned().collect();
                if acl.is_empty() {
                    model.acl.remove(&d.doc_id);
                } else {
                    model.acl.insert(d.doc_id.clone(), acl);
                }
            }
            Step::Delete(d) => {
                model.docs.remove(d);
                model.acl.remove(d);
            }
            Step::Grant(d, g) => {
                model.acl.entry(d.clone()).or_default().insert(g.clone());
            }
            Step::Revoke(d, g) => {
                if let Some(gs) = model.acl.get_mut(d) {
                    gs.remove(g);
                    if gs.is_empty() {
                        model.acl.remove(d);
                    }
                }
            }
            Step::Members(p, gs) => {
                if gs.is_empty() {
                    model.members.remove(p);
                } else {
                    model.members.insert(p.clone(), gs.iter().cloned().collect());
                }
            }
            Step::Row(id, Some(row)) => {
                model.rows.insert(*id, row.clone());
            }
            Step::Pad(id, Some(body)) => {
                model.pad.insert(*id, body.clone());
            }
            Step::Pad(id, None) => {
                model.pad.remove(id);
            }
            Step::Row(id, None) => {
                model.rows.remove(id);
            }
            Step::Renumber(id, n) => {
                if let Some(row) = model.rows.get_mut(id) {
                    row.1 = *n;
                }
            }
            Step::ToggleIndex => model.extra_index = !model.extra_index,
            Step::ToggleRetrieval => model.ri_dropped = !model.ri_dropped,
            Step::Generation => {}
        }
    }
}

fn random_doc(rng: &mut u64, model: &Model, next_id: &mut u32) -> DocumentInput {
    let replace = !model.docs.is_empty() && splitmix(rng).is_multiple_of(3);
    let (doc_id, version) = if replace {
        let keys: Vec<&String> = model.docs.keys().collect();
        let k = keys[(splitmix(rng) % keys.len() as u64) as usize].clone();
        let v = model.docs[&k].version + 1;
        (k, v)
    } else {
        *next_id += 1;
        (format!("d{}", *next_id), 1)
    };
    let n_chunks = 1 + (splitmix(rng) % 3) as usize;
    let chunks = (0..n_chunks)
        .map(|o| {
            let words: Vec<String> = (0..3 + splitmix(rng) % 6).map(|_| format!("w{}", splitmix(rng) % WORDS as u64)).collect();
            let vector: Vec<f32> = (0..DIM).map(|_| (splitmix(rng) % 1000) as f32 / 500.0 - 1.0).collect();
            ChunkInput { ordinal: o as u32, text: words.join(" "), vector }
        })
        .collect();
    let acl: Vec<String> = (0..splitmix(rng) % 3).map(|_| format!("g{}", splitmix(rng) % 4)).collect();
    DocumentInput { doc_id, version, tenant: format!("t{}", splitmix(rng) % 2), acl, attrs: vec![("n".into(), AttrValue::Int((splitmix(rng) % 100) as i64))], chunks }
}

fn random_txn(rng: &mut u64, model: &Model, next_id: &mut u32) -> Vec<Step> {
    let n = 1 + splitmix(rng) % 4;
    let mut steps = Vec::new();
    let mut m = model.clone();
    for _ in 0..n {
        let step = match splitmix(rng) % 17 {
            10..=12 => {
                let id = (splitmix(rng) % 60) as i64;
                if m.rows.contains_key(&id) && splitmix(rng).is_multiple_of(3) {
                    Step::Row(id, None)
                } else if m.rows.contains_key(&id) && splitmix(rng).is_multiple_of(2) {
                    Step::Renumber(id, (splitmix(rng) % 100) as i64)
                } else {
                    // one row in eight is long enough to live in a blob
                    let body = format!("b{} ", splitmix(rng) % 1000).repeat(if splitmix(rng).is_multiple_of(8) { 600 } else { 2 });
                    Step::Row(id, Some((format!("c{}", splitmix(rng) % 4), (splitmix(rng) % 100) as i64, id * 3 + 1, body)))
                }
            }
            13 => Step::ToggleIndex,
            15 => Step::ToggleRetrieval,
            // once a transaction: the move is chosen by the committed state
            16 if !steps.iter().any(|s| matches!(s, Step::Generation)) => Step::Generation,
            14 => Step::Members(format!("u{}", splitmix(rng) % 3), (0..splitmix(rng) % 3).map(|_| format!("g{}", splitmix(rng) % 4)).collect()),
            0..=5 => Step::Put(random_doc(rng, &m, next_id)),
            6 if !m.docs.is_empty() => {
                let keys: Vec<&String> = m.docs.keys().collect();
                Step::Delete(keys[(splitmix(rng) % keys.len() as u64) as usize].clone())
            }
            7 if !m.docs.is_empty() => {
                let keys: Vec<&String> = m.docs.keys().collect();
                let d = keys[(splitmix(rng) % keys.len() as u64) as usize].clone();
                Step::Grant(d, format!("g{}", splitmix(rng) % 4))
            }
            8 if !m.acl.is_empty() => {
                let keys: Vec<&String> = m.acl.keys().collect();
                let d = keys[(splitmix(rng) % keys.len() as u64) as usize].clone();
                let g = m.acl[&d].iter().next().unwrap().clone();
                Step::Revoke(d, g)
            }
            _ => Step::Members(format!("u{}", splitmix(rng) % 3), (0..splitmix(rng) % 3).map(|_| format!("g{}", splitmix(rng) % 4)).collect()),
        };
        apply(&mut m, std::slice::from_ref(&step));
        steps.push(step);
    }
    steps
}

fn stage(db: &Database, steps: &[Step], model: &Model) -> Result<()> {
    let mut extra_index = model.extra_index;
    let mut ri_dropped = model.ri_dropped;
    for s in steps {
        match s {
            Step::Row(id, Some((cat, n, u, body))) => {
                db.sql("INSERT OR REPLACE INTO kv VALUES ($1, $2, $3, $4, $5)", &[Value::Int(*id), Value::Text(cat.clone()), Value::Int(*n), Value::Int(*u), Value::Text(body.clone())])?;
            }
            Step::Row(id, None) => {
                db.sql("DELETE FROM kv WHERE id = $1", &[Value::Int(*id)])?;
            }
            Step::Pad(id, Some(body)) => {
                let v = pad_vector(*id, body).map_or(Value::Null, Value::Vector);
                db.sql("INSERT OR REPLACE INTO pad VALUES ($1, $2, $3)", &[Value::Int(*id), Value::Text(body.clone()), v])?;
            }
            Step::Pad(id, None) => {
                db.sql("DELETE FROM pad WHERE id = $1", &[Value::Int(*id)])?;
            }
            Step::Renumber(id, n) => {
                db.sql("UPDATE kv SET n = $2 WHERE id = $1", &[Value::Int(*id), Value::Int(*n)])?;
            }
            Step::ToggleIndex => {
                db.sql(if extra_index { "DROP INDEX kv_n" } else { "CREATE INDEX kv_n ON kv (n)" }, &[])?;
                extra_index = !extra_index;
            }
            Step::ToggleRetrieval => {
                db.sql(if ri_dropped { KV_RI } else { "DROP RETRIEVAL INDEX kv_ri" }, &[])?;
                ri_dropped = !ri_dropped;
            }
            Step::Generation => {
                let generations: Vec<_> = db.retrieval_status().into_iter().filter(|s| s.name == "kv_vec").collect();
                let sql = match generations.as_slice() {
                    [_] => Some("ALTER RETRIEVAL INDEX kv_vec REBUILD".to_string()),
                    [_, other] if other.role == "ready" => Some("ALTER RETRIEVAL INDEX kv_vec SWITCH".to_string()),
                    [_, other] if other.role == "previous" => Some(format!("ALTER RETRIEVAL INDEX kv_vec DROP GENERATION {}", other.generation)),
                    // still being built
                    _ => None,
                };
                if let Some(sql) = sql {
                    db.sql(&sql, &[])?;
                    let which = if sql.ends_with("REBUILD") { 0 } else if sql.ends_with("SWITCH") { 1 } else { 2 };
                    GENERATION_MOVES[which].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Step::Put(d) => db.put_document(d.clone())?,
            Step::Delete(d) => db.delete_document(d)?,
            Step::Grant(d, g) => db.grant(d, g)?,
            Step::Revoke(d, g) => db.revoke(d, g)?,
            Step::Members(p, gs) => db.set_membership(p, gs)?,
        }
    }
    Ok(())
}

/// `before_e14`: what is made while the file is open this time (the documents' space of a
/// new file, a retrieval index, a generation of one) is laid out as before E14, which is
/// what the spaces of files written by earlier versions go on with.
fn options(io: &Arc<SimIo>, budget: Option<usize>, before_e14: bool) -> Options {
    let io: Arc<dyn Io> = io.clone();
    // the simulation embeds waiting chunks itself, at points it chooses
    Options { memory_budget: budget, checkpoint_bytes: Some(48 * 1024), io: Some(io), manual_embedding: true, layouts_before_e14: before_e14, ..Options::default() }
}

fn schema() -> Schema {
    Schema { dim: DIM, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

/// Everything the database says must agree with the model; the violations found, with the
/// spec's codes.
fn verify(db: &Database, model: &Model, ctx: &str) -> Vec<String> {
    let mut out = Vec::new();
    let want = model.chunk_ids();
    for channel in ["base", "lexical", "dense"] {
        match db.scan(channel) {
            Ok(rows) => {
                let got: BTreeSet<String> = rows.into_iter().map(|r| r.0).collect();
                for missing in want.difference(&got) {
                    out.push(format!("{ctx}: LOST_ACK: {channel} lacks {missing}"));
                }
                for extra in got.difference(&want) {
                    out.push(format!("{ctx}: STALE_VERSION: {channel} holds {extra}"));
                }
            }
            Err(e) => out.push(format!("{ctx}: scan {channel} failed: {e}")),
        }
    }
    match db.acl_pairs() {
        Ok(acl) => {
            let acl: BTreeSet<(String, String)> = acl.into_iter().collect();
            if acl != model.acl_pairs() {
                out.push(format!("{ctx}: ACL differs: {} pairs vs {} expected", acl.len(), model.acl_pairs().len()));
            }
        }
        Err(e) => out.push(format!("{ctx}: acl pairs failed: {e}")),
    }
    if let Err(e) = db.check() {
        out.push(format!("{ctx}: index check: {e}"));
    }
    // the table row for row, and each index against it
    {
    let ids = |sql: &str, params: &[Value]| -> std::result::Result<Vec<i64>, String> {
        let rows = db.sql(sql, params).map_err(|e| e.to_string())?.pop().map(|r| r.rows).unwrap_or_default();
        Ok(rows.iter().map(|r| if let Some(Value::Int(i)) = r.first() { *i } else { -1 }).collect())
    };
    match db.sql("SELECT id, cat, n, u, body FROM kv ORDER BY id", &[]) {
        Ok(mut r) => {
            let got = r.pop().map(|x| x.rows).unwrap_or_default();
            let want: Vec<Vec<Value>> = model.rows.iter().map(|(id, (cat, n, u, body))| vec![Value::Int(*id), Value::Text(cat.clone()), Value::Int(*n), Value::Int(*u), Value::Text(body.clone())]).collect();
            if got != want {
                out.push(format!("{ctx}: TABLE: kv holds {} rows, the model {} (or their contents differ)", got.len(), want.len()));
            }
        }
        Err(e) => out.push(format!("{ctx}: TABLE: scan failed: {e}")),
    }
    match db.sql("SELECT id, body, v FROM pad ORDER BY id", &[]) {
        Ok(mut r) => {
            let got = r.pop().map(|x| x.rows).unwrap_or_default();
            let want: Vec<Vec<Value>> = model.pad.iter().map(|(id, body)| vec![Value::Int(*id), Value::Text(body.clone()), pad_vector(*id, body).map_or(Value::Null, Value::Vector)]).collect();
            if got != want {
                out.push(format!("{ctx}: TABLE: pad holds {} rows, the model {} (or their contents differ)", got.len(), want.len()));
            }
        }
        Err(e) => out.push(format!("{ctx}: TABLE: scan of pad failed: {e}")),
    }
    for c in 0..4 {
        let cat = format!("c{c}");
        let want: Vec<i64> = model.rows.iter().filter(|(_, r)| r.0 == cat && r.1 >= 10).map(|(id, _)| *id).collect();
        match ids("SELECT id FROM kv WHERE cat = $1 AND n >= 10 ORDER BY id", &[Value::Text(cat.clone())]) {
            Ok(got) if got == want => {}
            Ok(got) => out.push(format!("{ctx}: TABLE: index kv_cat gives {} rows for {cat}, the model {}", got.len(), want.len())),
            Err(e) => out.push(format!("{ctx}: TABLE: index kv_cat: {e}")),
        }
    }
    let want: Vec<i64> = model.rows.iter().filter(|(_, r)| r.1 >= 50).map(|(id, _)| *id).collect();
    match ids("SELECT id FROM kv WHERE n >= 50 ORDER BY id", &[]) {
        Ok(got) if got == want => {}
        Ok(got) => out.push(format!("{ctx}: TABLE: n >= 50 gives {} rows, the model {} (index kv_n: {})", got.len(), want.len(), model.extra_index)),
        Err(e) => out.push(format!("{ctx}: TABLE: n >= 50: {e}")),
    }
    for id in [0i64, 7, 23, 41, 59] {
        let want: Vec<i64> = model.rows.contains_key(&id).then_some(id).into_iter().collect();
        match ids("SELECT id FROM kv WHERE u = $1", &[Value::Int(id * 3 + 1)]) {
            Ok(got) if got == want => {}
            Ok(got) => out.push(format!("{ctx}: TABLE: unique index kv_u gives {got:?} for row {id}, the model {want:?}")),
            Err(e) => out.push(format!("{ctx}: TABLE: unique index kv_u: {e}")),
        }
    }
    match db.sql("SELECT tables()", &[]) {
        Ok(r) => {
            let indexes = r.first().and_then(|t| t.rows.first()).and_then(|row| row.get(4)).map(|v| serde_json::to_value(v).unwrap_or_default());
            let n = indexes.as_ref().and_then(|j| j.as_array()).map_or(0, Vec::len);
            if n != 2 + model.extra_index as usize {
                out.push(format!("{ctx}: TABLE: kv has {n} indexes, the model {}", 2 + model.extra_index as usize));
            }
        }
        Err(e) => out.push(format!("{ctx}: TABLE: catalog: {e}")),
    }
    }
    out.extend(verify_retrieval(db, model, ctx));
    let st = db.status();
    if st.documents != model.docs.len() || st.chunks != want.len() {
        out.push(format!("{ctx}: status counts {}/{} vs model {}/{}", st.documents, st.chunks, model.docs.len(), want.len()));
    }
    // searches return live chunks only, through every channel and for a principal
    let q = Query {
        channel: Channel::Hybrid,
        k: 5,
        principal: Some("u1".into()),
        text: Some("w1 w2 w3".into()),
        vector: Some(vec![0.1; DIM]),
        filter: None,
        approx: None,
        fusion: None,
        window: None,
    };
    for channel in [Channel::Lexical, Channel::Dense, Channel::Hybrid] {
        match db.search(&Query { channel, ..q.clone() }) {
            Ok(res) => {
                for h in res.hits {
                    if !want.contains(&h.chunk_id) {
                        out.push(format!("{ctx}: STALE_DELETED: {channel:?} returned {}", h.chunk_id));
                    }
                    let groups = model.members.get("u1").cloned().unwrap_or_default();
                    let acl = model.acl.get(&h.doc_id).cloned().unwrap_or_default();
                    if !groups.iter().any(|g| acl.contains(g)) {
                        out.push(format!("{ctx}: LEAK: {channel:?} returned {} to u1", h.chunk_id));
                    }
                }
            }
            Err(e) => out.push(format!("{ctx}: search {channel:?} failed: {e}")),
        }
    }
    out
}

/// The retrieval indexes over kv hold exactly the chunks of the model's rows: every row is a
/// document, every chunk has its postings, filters and the tenant column select the right
/// rows, and of the asynchronous index's chunks none is lost or marked as failed.
fn verify_retrieval(db: &Database, model: &Model, ctx: &str) -> Vec<String> {
    let mut out = Vec::new();
    let rows = |sql: &str, params: &[Value]| -> std::result::Result<Vec<Vec<Value>>, String> { Ok(db.sql(sql, params).map_err(|e| e.to_string())?.pop().map(|r| r.rows).unwrap_or_default()) };
    let docs: BTreeSet<String> = model.rows.keys().map(|id| id.to_string()).collect();
    let n_chunks: usize = model.rows.values().map(|r| split(&r.3, 400, 40).len()).sum();
    let mut names: Vec<&str> = if model.ri_dropped { vec!["kv_vec", "pad_v"] } else { vec!["kv_ri", "kv_vec", "pad_v"] };
    // the first row of pad with a vector is the nearest to it, and its chunk is its body
    if let Some((id, body, v)) = model.pad.iter().find_map(|(id, body)| Some((*id, body, pad_vector(*id, body)?))) {
        match rows("SELECT id, text FROM retrieve(pad_v, vector => $1) LIMIT 1", &[Value::Vector(v)]) {
            Ok(got) if got == [vec![Value::Int(id), Value::Text(body.clone())]] => {}
            Ok(got) => out.push(format!("{ctx}: RETRIEVAL: pad_v gives {:?} for the vector of row {id}", got.first().and_then(|r| r.first()))),
            Err(e) => out.push(format!("{ctx}: RETRIEVAL: pad_v: {e}")),
        }
    }
    names.sort_unstable();
    match rows("SELECT retrieval_indexes()", &[]) {
        Ok(got) => {
            let mut have: Vec<String> = got.iter().map(|r| if let Some(Value::Text(n)) = r.first() { n.clone() } else { String::new() }).collect();
            have.sort_unstable();
            // an index with two generations is listed once for each
            have.dedup();
            if have != names {
                out.push(format!("{ctx}: RETRIEVAL: the indexes are {have:?}, the model has {names:?}"));
                return out;
            }
            for r in &got {
                if let (Some(Value::Text(name)), Some(Value::Int(chunks)), Some(Value::Int(current)), Some(Value::Int(pending)), Some(Value::Int(failed))) = (r.first(), r.get(3), r.get(7), r.get(8), r.get(9)) {
                    let vectors_ok = name != "kv_vec" || (current + pending == *chunks && *failed == 0);
                    // a generation still being filled holds some of the rows; any other, all
                    let building = matches!(r.get(12), Some(Value::Text(role)) if role == "building");
                    let n_chunks = if name == "pad_v" { model.pad.len() } else { n_chunks };
                    let chunks_ok = if building { *chunks as usize <= n_chunks } else { *chunks as usize == n_chunks };
                    if !chunks_ok || !vectors_ok {
                        out.push(format!("{ctx}: RETRIEVAL: {name} holds {chunks} chunks ({current} current, {pending} pending, {failed} failed), the model {n_chunks}"));
                    }
                }
            }
        }
        Err(e) => out.push(format!("{ctx}: RETRIEVAL: listing the indexes failed: {e}")),
    }
    let of_pad: BTreeSet<String> = model.pad.keys().map(|id| id.to_string()).collect();
    for name in &names {
        let (docs, n_chunks) = if *name == "pad_v" { (&of_pad, of_pad.len()) } else { (&docs, n_chunks) };
        for channel in ["base", "lexical"] {
            match rows(&format!("SELECT scan('{channel}', '{name}')"), &[]) {
                Ok(got) => {
                    let have: BTreeSet<String> = got.iter().filter_map(|r| if let Some(Value::Text(d)) = r.get(1) { Some(d.clone()) } else { None }).collect();
                    if got.len() != n_chunks || have != *docs {
                        let (lost, stale) = (docs.difference(&have).count(), have.difference(docs).count());
                        out.push(format!("{ctx}: RETRIEVAL: {name} {channel} holds {} chunks of {} rows, the model {n_chunks} of {} ({lost} rows missing: LOST_ACK, {stale} not in the table: ORPHAN)", got.len(), have.len(), docs.len()));
                    }
                }
                Err(e) => out.push(format!("{ctx}: RETRIEVAL: scan {name} {channel} failed: {e}")),
            }
        }
    }
    if !model.ri_dropped {
        let ids = |sql: &str, params: &[Value]| -> std::result::Result<BTreeSet<i64>, String> { Ok(rows(sql, params)?.iter().filter_map(|r| if let Some(Value::Int(i)) = r.first() { Some(*i) } else { None }).collect()) };
        // a row is found by its own text, and nothing that is not a row is found
        let sample: Vec<i64> = model.rows.keys().copied().step_by((model.rows.len() / 3).max(1)).collect();
        for id in sample {
            let token = model.rows[&id].3.split(' ').next().unwrap_or_default().to_string();
            let same: BTreeSet<i64> = model.rows.iter().filter(|(_, r)| r.3.split(' ').next() == Some(token.as_str())).map(|(i, _)| *i).collect();
            match ids("SELECT id FROM retrieve(kv_ri, text => $1) LIMIT 1000", &[Value::Text(token.clone())]) {
                Ok(got) => {
                    if !same.is_subset(&got) || got.iter().any(|i| !model.rows.contains_key(i)) {
                        out.push(format!("{ctx}: RETRIEVAL: {token:?} finds rows {got:?}, the rows holding it are {same:?}"));
                    }
                }
                Err(e) => out.push(format!("{ctx}: RETRIEVAL: search for {token:?} failed: {e}")),
            }
            // the same search under a filter and for a tenant: only rows that pass
            match ids("SELECT id FROM retrieve(kv_ri, text => $1) WHERE n >= 50 AND cat = 'c1' LIMIT 1000", &[Value::Text(token.clone())]) {
                Ok(got) => {
                    let want: BTreeSet<i64> = same.iter().copied().filter(|i| model.rows[i].1 >= 50 && model.rows[i].0 == "c1").collect();
                    if !want.is_subset(&got) || got.iter().any(|i| model.rows.get(i).is_none_or(|r| r.1 < 50 || r.0 != "c1")) {
                        out.push(format!("{ctx}: RETRIEVAL: {token:?} with n >= 50 and cat c1 finds {got:?}, expected at least {want:?} and only such rows"));
                    }
                }
                Err(e) => out.push(format!("{ctx}: RETRIEVAL: filtered search for {token:?} failed: {e}")),
            }
        }
    }
    out
}

/// After the waiting chunks got their vectors: none waits, and a row is the nearest to the
/// vector of its own first chunk.
fn verify_vectors(db: &Database, model: &Model, ctx: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some((_, row)) = model.rows.iter().next() else { return out };
    let first = |text: &str| split(text, 400, 40).first().map(|c| text[c.clone()].to_string());
    let Some(chunk) = first(&row.3) else { return out };
    match db.sql("SELECT id, score FROM retrieve(kv_vec, vector => $1, model => 'dst') LIMIT 1", &[Value::Vector(dst_vector(&chunk))]) {
        Ok(mut r) => {
            let got = r.pop().map(|x| x.rows).unwrap_or_default();
            let ok = match got.first().map(|r| (r.first(), r.get(1))) {
                Some((Some(Value::Int(id)), Some(Value::Float(d)))) => *d < 1e-9 && model.rows.get(id).is_some_and(|r| first(&r.3).as_ref() == Some(&chunk)),
                _ => false,
            };
            if !ok {
                out.push(format!("{ctx}: RETRIEVAL: the nearest chunk to a row's own vector is {got:?}"));
            }
        }
        Err(e) => out.push(format!("{ctx}: RETRIEVAL: dense search failed: {e}")),
    }
    out
}

/// What a simulation run found.
/// How often the simulations of this process started a generation, switched to one and
/// dropped one: for a test to see that all three happen.
pub static GENERATION_MOVES: [std::sync::atomic::AtomicUsize; 3] = [const { std::sync::atomic::AtomicUsize::new(0) }; 3];

/// See `Report::vacuums_left_free`.
pub const LEFT_FREE: u64 = 32;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub rounds: u64,
    pub crash_points: u64,
    pub commits: u64,
    pub checkpoints: u64,
    /// Compactions (`VACUUM`) that ran to their end, the bytes the files lost by them, and
    /// the power losses that came in the middle of one.
    pub vacuums: u64,
    pub vacuumed_bytes: u64,
    pub vacuum_crashes: u64,
    /// Compactions that left more than `LEFT_FREE` pages free beside the share a file keeps
    /// for its next checkpoint (a 64th of the pages in use), and the most that any left.
    pub vacuums_left_free: u64,
    pub vacuum_left_most: u64,
    /// Times more was committed in a row than a log segment holds.
    pub log_bursts: u64,
    /// Of those: compactions that found spaces laid out as before E14 and wrote them as
    /// now, and power losses in a compaction that had that to do.
    pub brought_up: u64,
    pub brought_up_crashes: u64,
    /// Compactions of a file as it was opened after a power loss, with what its log held in
    /// no checkpoint yet.
    pub vacuums_on_open: u64,
    /// Crashes after which the file held exactly the acknowledged commits, and those after
    /// which the unacknowledged commit in flight had landed whole.
    pub acked_only: u64,
    pub in_flight_kept: u64,
    /// Unsynced writes the simulated device kept, dropped or tore at the crashes.
    pub writes_kept: u64,
    pub writes_dropped: u64,
    pub writes_torn: u64,
    pub violations: Vec<String>,
}

/// Run `rounds` rounds of `crashes` power losses each from `seed`; odd rounds run under a
/// small memory budget (paged mode), even rounds without one. Two rounds of every four
/// begin as a file of before E14 does, with its spaces laid out as they were then, and are
/// opened in turn by a program that lays out what it makes that way and by one that does
/// it as now: such a file holds spaces of both kinds, as an older file does once an index
/// has been made or rebuilt in it.
pub fn simulate(seed: u64, rounds: u64, crashes: u64) -> Report {
    let mut rng = seed;
    let mut report = Report { rounds, ..Report::default() };
    for round in 0..rounds {
        let budget = (round % 2 == 1).then_some(8 << 20);
        let older = round % 4 >= 2;
        // whether the program that has the file open lays out what it makes as before E14
        let mut old_program = older;
        let io = Arc::new(SimIo::new());
        let mut db = match Database::create_with("sim.qsql", schema(), options(&io, budget, older)).map(ready) {
            Ok(db) => db,
            Err(e) => {
                report.violations.push(format!("round {round}: create failed: {e}"));
                continue;
            }
        };
        let mut model = Model::default();
        let mut next_id = 0u32;
        if let Err(e) = db.sql(SETUP, &[]) {
            report.violations.push(format!("round {round}: creating the table failed: {e}"));
            continue;
        }
        let mut acked_csn = db.status().csn;
        let mut done = 0;
        while done < crashes {
            // some commits, then a power loss within the next few I/O calls
            let warm = 1 + splitmix(&mut rng) % 12;
            for _ in 0..warm {
                let steps = random_txn(&mut rng, &model, &mut next_id);
                if db.begin().is_err() || stage(&db, &steps, &model).is_err() {
                    report.violations.push(format!("round {round}: staging failed without a power loss"));
                    break;
                }
                if splitmix(&mut rng).is_multiple_of(20) {
                    let _ = db.rollback();
                    continue;
                }
                match db.commit() {
                    Ok(csn) => {
                        apply(&mut model, &steps);
                        acked_csn = csn;
                        report.commits += 1;
                    }
                    Err(e) => report.violations.push(format!("round {round}: commit failed without a power loss: {e}")),
                }
            }
            // now and then the model catches up with the chunks that wait for it
            if splitmix(&mut rng).is_multiple_of(3) {
                match db.embed_pending() {
                    Ok(_) => acked_csn = db.status().csn,
                    Err(e) => report.violations.push(format!("round {round}: embedding failed without a power loss: {e}")),
                }
            }
            if splitmix(&mut rng).is_multiple_of(4) {
                if let Err(e) = db.checkpoint() {
                    report.violations.push(format!("round {round}: checkpoint failed without a power loss: {e}"));
                } else {
                    report.checkpoints += 1;
                }
            }
            // now and then more is committed than a log segment holds: the log goes on in
            // another segment, at the end of a file that has no such room before it, and the
            // one it leaves is a hole of as many pages. In turn rows of some KB, which share
            // pages, and rows of several pages each; some of the ones there go first
            if splitmix(&mut rng).is_multiple_of(6) {
                let long = splitmix(&mut rng).is_multiple_of(2);
                let mut burst: Vec<Vec<Step>> = Vec::new();
                let gone: Vec<Step> = model.pad.keys().filter(|_| splitmix(&mut rng).is_multiple_of(3)).map(|id| Step::Pad(*id, None)).collect();
                if !gone.is_empty() {
                    burst.push(gone);
                }
                for _ in 0..12 {
                    burst.push(if long {
                        vec![Step::Pad(1000 + (splitmix(&mut rng) % 5) as i64, Some(format!("w{} ", splitmix(&mut rng) % 1000).repeat(24_000)))]
                    } else {
                        (0..18).map(|_| Step::Pad((splitmix(&mut rng) % 300) as i64, Some(format!("p{} ", splitmix(&mut rng) % 1000).repeat(1_300)))).collect()
                    });
                }
                for steps in burst {
                    if db.begin().is_err() || stage(&db, &steps, &model).is_err() {
                        report.violations.push(format!("round {round}: staging rows by the megabyte failed without a power loss"));
                        break;
                    }
                    match db.commit() {
                        Ok(csn) => {
                            apply(&mut model, &steps);
                            acked_csn = csn;
                            report.commits += 1;
                        }
                        Err(e) => report.violations.push(format!("round {round}: commit of rows by the megabyte failed without a power loss: {e}")),
                    }
                }
                report.log_bursts += 1;
            }
            // now and then the file is made as small as what it holds, and holds the same
            if splitmix(&mut rng).is_multiple_of(5) {
                let long = io.len().unwrap_or(0);
                let to_bring_up = !old_program && db.status().storage.older_layouts;
                match db.vacuum() {
                    Ok(bytes) => {
                        report.vacuums += 1;
                        report.vacuumed_bytes += bytes;
                        report.brought_up += to_bring_up as u64;
                        if !old_program && db.status().storage.older_layouts {
                            report.violations.push(format!("round {round}: a compaction left something in a layout of before E14"));
                        }
                        report.violations.extend(verify(&db, &model, &format!("round {round} after a compaction")));
                        // how much it left free: next to nothing, but for what takes pages in
                        // a row and found none (the log's segment, which is 64 of them)
                        let s = db.status().storage;
                        let left = (s.pages - s.used_pages.min(s.pages)).saturating_sub(s.used_pages / 64) as u64;
                        report.vacuums_left_free += (left > LEFT_FREE) as u64;
                        report.vacuum_left_most = report.vacuum_left_most.max(left);
                        // what it says is what the file lost, the changes that were in the log included
                        let lost = long.saturating_sub(io.len().unwrap_or(0));
                        if bytes != lost {
                            report.violations.push(format!("round {round}: a compaction said {bytes} bytes, and the file of {long} lost {lost}"));
                        }
                        // a file that is as small as it gets is left as long as it is
                        let small = io.len().unwrap_or(0);
                        match db.vacuum() {
                            Ok(_) if io.len().unwrap_or(0) > small => {
                                report.violations.push(format!("round {round}: a compaction made a file of {small} bytes longer: {}", io.len().unwrap_or(0)))
                            }
                            Ok(_) => {}
                            Err(e) => report.violations.push(format!("round {round}: a second compaction failed without a power loss: {e}")),
                        }
                    }
                    Err(e) => report.violations.push(format!("round {round}: compaction failed without a power loss: {e}")),
                }
            }
            io.fail_after(1 + splitmix(&mut rng) % 25);
            let mut in_flight: Option<Vec<Step>> = None;
            let mut failed = false;
            for _ in 0..40 {
                let steps = random_txn(&mut rng, &model, &mut next_id);
                if db.begin().is_err() || stage(&db, &steps, &model).is_err() {
                    failed = true;
                    break;
                }
                match db.commit() {
                    Ok(csn) => {
                        apply(&mut model, &steps);
                        acked_csn = csn;
                        report.commits += 1;
                    }
                    Err(_) => {
                        in_flight = Some(steps);
                        failed = true;
                        break;
                    }
                }
                if splitmix(&mut rng).is_multiple_of(5) {
                    match db.checkpoint() {
                        Ok(()) => report.checkpoints += 1,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if splitmix(&mut rng).is_multiple_of(6) {
                    // a compaction makes more calls than a commit: the power goes somewhere
                    // in it, or after it
                    io.fail_after(1 + splitmix(&mut rng) % 400);
                    let to_bring_up = !old_program && db.status().storage.older_layouts;
                    match db.vacuum() {
                        Ok(bytes) => {
                            report.vacuums += 1;
                            report.vacuumed_bytes += bytes;
                            report.brought_up += to_bring_up as u64;
                            io.fail_after(1 + splitmix(&mut rng) % 25);
                        }
                        Err(e) => {
                            if io.is_down() {
                                report.vacuum_crashes += 1;
                                report.brought_up_crashes += to_bring_up as u64;
                            } else {
                                report.violations.push(format!("round {round}: compaction failed without a power loss: {e}"));
                            }
                            failed = true;
                            break;
                        }
                    }
                }
            }
            if !failed {
                report.violations.push(format!("round {round}: the scheduled power loss did not happen"));
                break;
            }
            drop(db);
            let stats = io.crash(splitmix(&mut rng));
            done += 1;
            report.crash_points += 1;
            let ctx = format!("round {round} crash {done}");
            old_program = older && done % 2 == 0;
            db = match Database::open_with("sim.qsql", options(&io, budget, old_program)).map(ready) {
                Ok(db) => db,
                Err(e) => {
                    report.violations.push(format!("{ctx}: reopen failed: {e}"));
                    break;
                }
            };
            let csn = db.status().csn;
            if csn == acked_csn {
                report.acked_only += 1;
            } else if csn == acked_csn + 1 {
                // the commit in flight landed whole
                if let Some(steps) = in_flight.take() {
                    apply(&mut model, &steps);
                }
                acked_csn = csn;
                report.in_flight_kept += 1;
            } else {
                report.violations.push(format!("{ctx}: {}: csn {csn} after acknowledged {acked_csn}", if csn < acked_csn { "LOST_ACK" } else { "PHANTOM" }));
            }
            report.violations.extend(verify(&db, &model, &ctx));
            // every third time the file is compacted as it was opened: what its log held is
            // in no checkpoint, and nothing was committed since
            if done % 3 == 0 {
                let to_bring_up = !old_program && db.status().storage.older_layouts;
                match db.vacuum() {
                    Ok(bytes) => {
                        report.vacuums += 1;
                        report.vacuums_on_open += 1;
                        report.vacuumed_bytes += bytes;
                        report.brought_up += to_bring_up as u64;
                        report.violations.extend(verify(&db, &model, &format!("{ctx}, compacted as it was opened")));
                    }
                    Err(e) => report.violations.push(format!("{ctx}: compacting the file as it was opened failed: {e}")),
                }
            }
            // the vectors still owed arrive, and a row is found by its own
            match db.embed_pending() {
                Ok(p) if p.waiting == 0 && !p.outage => {
                    acked_csn = db.status().csn;
                    report.violations.extend(verify_vectors(&db, &model, &ctx));
                }
                Ok(p) => report.violations.push(format!("{ctx}: RETRIEVAL: {} chunks still wait after embedding", p.waiting)),
                Err(e) => report.violations.push(format!("{ctx}: RETRIEVAL: embedding after reopen failed: {e}")),
            }
            // and the reopened database keeps working, including through a checkpoint
            let steps = random_txn(&mut rng, &model, &mut next_id);
            let ok = db.begin().and_then(|_| stage(&db, &steps, &model)).and_then(|_| db.commit());
            match ok {
                Ok(csn) => {
                    acked_csn = csn;
                    apply(&mut model, &steps);
                    report.commits += 1;
                }
                Err(e) => report.violations.push(format!("{ctx}: commit after reopen failed: {e}")),
            }
            match db.checkpoint() {
                Ok(()) => report.checkpoints += 1,
                Err(e) => report.violations.push(format!("{ctx}: checkpoint after reopen failed: {e}")),
            }
            report.violations.extend(verify(&db, &model, &format!("{ctx} after")));
            if let Some(last) = report.violations.last() {
                if report.violations.len() > 50 {
                    report.violations.push(format!("{ctx}: stopping after {last}"));
                    return report;
                }
            }
            let _ = stats;
        }
        let s = io.stats();
        report.writes_kept += s.kept;
        report.writes_dropped += s.dropped;
        report.writes_torn += s.torn;
    }
    report
}

/// Without a crash, a clean close and reopen (with and without a budget) give back the same
/// database and leave nothing to replay.
pub fn clean_reopen(seed: u64) -> Vec<String> {
    let mut rng = seed;
    let mut out = Vec::new();
    let io = Arc::new(SimIo::new());
    let mut model = Model::default();
    let mut next_id = 0u32;
    {
        let db = match Database::create_with("sim.qsql", schema(), options(&io, None, seed % 2 == 1)).map(ready) {
            Ok(db) => db,
            Err(e) => return vec![format!("create failed: {e}")],
        };
        if let Err(e) = db.sql(SETUP, &[]) {
            return vec![format!("creating the table failed: {e}")];
        }
        for _ in 0..30 {
            let steps = random_txn(&mut rng, &model, &mut next_id);
            if db.begin().and_then(|_| stage(&db, &steps, &model)).and_then(|_| db.commit()).is_ok() {
                apply(&mut model, &steps);
            }
        }
        out.extend(verify(&db, &model, "before close"));
    }
    for budget in [Some(8 << 20), None, Some(8 << 20)] {
        let db = match Database::open_with("sim.qsql", options(&io, budget, false)).map(ready) {
            Ok(db) => db,
            Err(e) => {
                out.push(format!("reopen failed: {e}"));
                return out;
            }
        };
        if db.status().storage.wal_bytes_since_checkpoint != 0 {
            out.push("a clean close left log to replay".into());
        }
        out.extend(verify(&db, &model, "after reopen"));
        if let Err(e) = db.vacuum() {
            out.push(format!("compaction failed: {e}"));
        }
        out.extend(verify(&db, &model, "after a compaction"));
        let steps = random_txn(&mut rng, &model, &mut next_id);
        if db.begin().and_then(|_| stage(&db, &steps, &model)).and_then(|_| db.commit()).is_ok() {
            apply(&mut model, &steps);
        }
        out.extend(verify(&db, &model, "after reopen and commit"));
    }
    out
}

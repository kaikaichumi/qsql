//! The committed state: documents, chunk slots and every derived structure (postings, BM25
//! statistics, attribute columns, ACL bitmaps, vectors and the approximate index). A commit
//! applies all of a transaction's operations under one write lock, so a search sees either none
//! or all of them.
//!
//! Since E5 the large structures (vectors, the int8 copy, posting runs, partition rows, the
//! chunks' text and terms) live in the store once a checkpoint wrote them, and are read through
//! its page pool under a memory budget. Since E5.5 so does everything that grows with the
//! collection: the chunk columns (document, version, ordinal, length, blob address, tenant,
//! attributes) are paged arrays, the document names and the term vocabulary are on-disk
//! dictionaries, each term's addresses, bounds and document frequencies are a row of a paged
//! array, and each document's name, ACL set and slots are a row with two small blobs. What
//! stays resident is proportional to what changed since the last checkpoint, plus small
//! per-group, per-tenant and per-partition structures. What a checkpoint records of the rest
//! is `Snapshot`, now a few bytes per page rather than a copy of the collection.
//!
//! A slot freed by a commit is reused only after the next checkpoint, so that a crash and the
//! replay of the log from that checkpoint never meet a slot whose on-disk rows belong to a
//! later chunk.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::ann::{l2, load_rate, update_rate, AnnResult, Data, Ivf, IvfMeta, ScanPlan, NONE};
use crate::bitmap::Bitmap;
use crate::calibration::{self, Calibration, Saved};
use crate::dict::{DictMeta, DiskDict};
use crate::error::{Error, Result};
use crate::filter::{Columns, Filter, TENANT};
use crate::hash::FastMap;
use crate::int8::{Quantized, Sidecar};
use crate::lexical::{self, get_varint, put_varint, Index, LexStats, Loaded, Posting, Postings, ScopeStats, MAX_LEN, MAX_TF};
use crate::model::{AttrType, AttrValue, FusionProfile, Hit, Schema, StatsScope};
use crate::paged::{PagedArray, PagedMeta};
use crate::termrows::{SizedMeta, TermRows};
use crate::prof::{span, P};
use crate::store::{BlobRef, Checkpoint, Pod, Store};
use crate::table::{Generations, RetrievalDef, RowRef, SchemaMeta, TableOp, Tables, TablesMeta, VectorSource, VectorsMeta, View};
use crate::value::Value;
use crate::vectors::{BySlot, Shared, Vectors};
use crate::text::{Analyzer, TermCounts};

/// Exact scans with at least this much work (eligible chunks × dimensions) use several threads.
const PARALLEL_WORK: usize = 1 << 22;
const MAX_THREADS: usize = 8;
/// Share of eligible chunks an exact scan re-ranks in f32, assumed before any scan ran.
const INITIAL_EXACT_RERANK_RATE: f64 = 0.05;
/// A document without an ACL set.
const NONE_SET: u32 = u32::MAX;
/// What a snapshot starts with since E7: a marker no E5.5 snapshot can start with (its first
/// bytes are the dimension as a varint, at most 4096), then the snapshot format's version.
const SNAPSHOT_MAGIC: [u8; 4] = [0xFF, b'Q', b'S', b'N'];
/// E9 changed no layout of the snapshot itself: its version tells that the term rows and
/// posting runs it points to may be in the forms E9 writes (see `lexical`), which earlier
/// versions cannot read.
/// E10 likewise: long posting runs may be in blocks. E11 added the generations of the
/// retrieval indexes to the head. E14 (there is no 12 or 13: those versions changed nothing
/// in the file) added the layout of each space, the names of what a reader has to know
/// beyond this version, and tells that a table's long rows may lie as E14 writes them (see
/// `table`).
const SNAPSHOT_VERSION: u8 = 14;
const SNAPSHOT_E14: u8 = 14;
const SNAPSHOT_E11: u8 = 11;
const SNAPSHOT_E8: u8 = 8;
/// E7's: one space, then the tables.
const SNAPSHOT_E7: u8 = 7;

/// Words of a chunk slot's row: document, version (two words), ordinal, length, flags and the
/// blob address.
const SLOT_ROW: usize = 10;
/// Words of a document's row: name blob, ACL set, slots blob, slot count.
const DOC_ROW: usize = 10;

pub struct PreparedChunk {
    pub ordinal: u32,
    pub text: String,
    /// Where the text lies in that of the row it comes from (`retrieval::row_text`): first
    /// byte, length.
    pub at: Option<(u32, u32)>,
    pub vector: Vec<f32>,
    /// The distinct terms and their frequencies.
    pub terms: TermCounts,
    pub len: u32,
    /// Index partition chosen at commit time; NONE lets the state choose.
    pub part: u32,
}

pub struct PreparedDoc {
    pub doc_id: String,
    pub version: i64,
    pub tenant: String,
    pub acl: Vec<String>,
    /// In schema order.
    pub attrs: Vec<AttrValue>,
    pub chunks: Vec<PreparedChunk>,
    pub of_row: OfRow,
}

pub enum Op {
    Put(PreparedDoc),
    Delete(String),
    Grant(String, String),
    Revoke(String, String),
    Members(String, Vec<String>),
    /// Vectors for chunks stored without one: (document, version, ordinal, vector). A chunk
    /// that is gone or replaced by then is skipped.
    Vectors(Vec<(String, i64, u32, Vec<f32>)>),
    /// Chunks whose embedding failed, and why.
    Failed(Vec<(String, i64, u32)>, String),
    /// Failed chunks wait for an embedding again.
    Retry,
    /// Install (the JSON as written) or remove the space's fusion profile.
    Profile(Option<String>),
    /// Who may see a document and its attributes change; its chunks, their postings and
    /// their vectors stay as they are.
    Meta { doc_id: String, acl: Vec<String>, attrs: Vec<AttrValue> },
}

/// One operation of a commit and the space it applies to.
pub struct SpaceOp {
    pub space: u32,
    pub op: Op,
}

/// Which groups each principal belongs to.
pub type Members = HashMap<String, BTreeSet<String>>;

/// Decoded runs of terms no commit has changed since they were read.
#[derive(Default)]
struct Warm {
    map: FastMap<u32, Arc<Loaded>>,
    bytes: usize,
}

impl Warm {
    fn remove(&mut self, t: u32) {
        self.take(t);
    }

    /// Remove and return what is held of the term.
    fn take(&mut self, t: u32) -> Option<Arc<Loaded>> {
        let l = self.map.remove(&t)?;
        self.bytes -= l.resident_bytes();
        Some(l)
    }

    /// Keep `l` if it is not too large a share of `cap`, dropping others to make room.
    fn insert(&mut self, t: u32, l: &Arc<Loaded>, cap: usize) {
        let size = l.resident_bytes();
        if size > cap / 4 {
            return;
        }
        while self.bytes + size > cap {
            let Some(&other) = self.map.keys().next() else { break };
            self.remove(other);
        }
        if self.map.insert(t, l.clone()).is_none() {
            self.bytes += size;
        }
    }
}

/// Interned strings in memory (tenants, text attribute values): value -> id and id -> value.
#[derive(Default)]
struct Dict {
    ids: HashMap<String, u32>,
    values: Vec<String>,
}

impl Dict {
    fn from_values(values: Vec<String>) -> Self {
        let ids = values.iter().enumerate().map(|(i, v)| (v.clone(), i as u32)).collect();
        Dict { ids, values }
    }

    fn id(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.ids.get(s) {
            return i;
        }
        let i = self.values.len() as u32;
        self.values.push(s.to_string());
        self.ids.insert(s.to_string(), i);
        i
    }

    fn bytes(&self) -> usize {
        self.values.iter().map(|v| v.len() * 2 + 72).sum()
    }
}

/// One attribute for every slot, paged.
enum Column {
    Int(PagedArray<i64>),
    Text(PagedArray<u32>, Dict),
}

#[derive(Serialize, Deserialize)]
enum ColumnMeta {
    Int(PagedMeta),
    Text(PagedMeta, Vec<String>),
}

/// What a document has from the row it was made of, so that the log need not hold it a second
/// time: the row is in the same commit, or in an earlier one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OfRow {
    Nothing,
    /// The texts of its chunks: each has its place there.
    Texts,
    /// And its vector: that of the column the index reads.
    TextsAndVector,
}

/// The text of a chunk, as the space knows it.
#[derive(Debug, PartialEq)]
enum ChunkText {
    Here(String),
    /// In the text of its row (`retrieval::row_text`): first byte, length.
    At(u32, u32),
}

/// What is kept per chunk beyond the columns: its terms (for removing it from the index) and
/// its text.
struct ChunkBlob {
    terms: Vec<(u32, u32)>,
    text: ChunkText,
}

/// A `ChunkBlob` of borrowed parts: the same bytes when written before E14.
#[derive(Serialize)]
struct ChunkBlobRef<'a> {
    terms: &'a [(u32, u32)],
    text: &'a str,
}

impl ChunkBlob {
    /// As a space of `layout` writes it. Before E14: every term with its frequency in the
    /// order of the text (postcard), then the text. Of the list only the terms are ever
    /// read, to take the chunk's postings out again; since E14 they stand in ascending
    /// order, each as the difference to the one before, and take half the room (968 bytes
    /// a passage before, of whose text 800).
    ///
    /// Behind the terms follows the text; since 0.14.0 a byte that says whether it does (0),
    /// or where in its row's text it lies (1, first byte, length: `at`). The text used to be
    /// in the file twice, a third of it all in a database of texts alone.
    ///
    /// `ids` is room to sort the terms in, kept by the caller from one chunk to the next.
    fn encode_parts(terms: &[(u32, u32)], text: &str, at: Option<(u32, u32)>, layout: Layout, ids: &mut Vec<u32>) -> Result<Vec<u8>> {
        if layout.chunk_blobs == 0 {
            return postcard::to_allocvec(&ChunkBlobRef { terms, text }).map_err(|e| Error::Storage(e.to_string()));
        }
        ids.clear();
        ids.extend(terms.iter().map(|&(t, _)| t));
        ids.sort_unstable();
        // exactly as long as it gets: it is kept as it is until the checkpoint writes it
        let varint = |x: u32| (32 - (x | 1).leading_zeros()).div_ceil(7) as usize;
        let at = at.filter(|_| layout.chunk_blobs >= 2);
        let mut size = varint(ids.len() as u32) + (layout.chunk_blobs >= 2) as usize + at.map_or(text.len(), |(from, len)| varint(from) + varint(len));
        let mut last = 0;
        for &t in ids.iter() {
            size += varint(t - last);
            last = t;
        }
        let mut out = Vec::with_capacity(size);
        put_varint(&mut out, ids.len() as u32);
        let mut last = 0;
        for &t in ids.iter() {
            put_varint(&mut out, t - last);
            last = t;
        }
        if layout.chunk_blobs >= 2 {
            out.push(at.is_some() as u8);
        }
        match at {
            Some((from, len)) => {
                put_varint(&mut out, from);
                put_varint(&mut out, len);
            }
            None => out.extend_from_slice(text.as_bytes()),
        }
        debug_assert_eq!(out.len(), size);
        Ok(out)
    }

    fn decode(bytes: &[u8], layout: Layout) -> Option<ChunkBlob> {
        if layout.chunk_blobs == 0 {
            let (terms, text) = postcard::from_bytes(bytes).ok()?;
            return Some(ChunkBlob { terms, text: ChunkText::Here(text) });
        }
        let mut at = 0;
        let n = get_varint(bytes, &mut at)? as usize;
        let mut terms = Vec::with_capacity(n.min(bytes.len()));
        let mut last = 0u32;
        for _ in 0..n {
            last = last.checked_add(get_varint(bytes, &mut at)?)?;
            terms.push((last, 0));
        }
        if layout.chunk_blobs >= 2 {
            at += 1;
            if *bytes.get(at - 1)? == 1 {
                let (from, len) = (get_varint(bytes, &mut at)?, get_varint(bytes, &mut at)?);
                return Some(ChunkBlob { terms, text: ChunkText::At(from, len) });
            }
        }
        Some(ChunkBlob { terms, text: ChunkText::Here(String::from_utf8(bytes[at..].to_vec()).ok()?) })
    }
}

/// How a space writes what E14 changed. A space keeps the layout it was made with until a
/// `VACUUM` writes it in the layout of now (`Space::to_layout`): one of a file written before
/// E14 is read and written as it is, and what is made in that file afterwards (a retrieval
/// index, a generation of one) is written the new way from the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    /// How a chunk's blob is written (`ChunkBlob`): 0 as before E14, 1 always with the text.
    chunk_blobs: u8,
    /// The rows of the terms by size (`termrows`), not in one array of whole rows.
    sized_term_rows: bool,
}

impl Layout {
    pub const BEFORE_E14: Layout = Layout { chunk_blobs: 0, sized_term_rows: false };
    pub const E14: Layout = Layout { chunk_blobs: 2, sized_term_rows: true };
}

/// A chunk slot's row, decoded.
struct SlotMeta {
    doc: u32,
    version: i64,
    ordinal: u32,
    len: u32,
    text_empty: bool,
    blob: BlobRef,
}

fn encode_u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn decode_u32s(b: &[u8]) -> Vec<u32> {
    b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

/// A document's row while it is in memory: touched since the last checkpoint.
struct FreshDoc {
    /// The name, for a document whose name blob is not written yet.
    name: Option<String>,
    name_blob: BlobRef,
    acl: u32,
    slots: Vec<u32>,
    slots_blob: BlobRef,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DocMeta {
    names: DictMeta,
    rows: PagedMeta,
}

/// The documents: name -> index (on-disk dictionary) and, per index, a row holding the
/// name's blob, the ACL set and the live slots' blob. Documents keep their row after deletion
/// (their name and ACL entries persist, as written).
struct DocTable {
    names: DiskDict,
    rows: PagedArray<u32>,
    fresh: HashMap<u32, FreshDoc>,
    store: Arc<Store>,
}

impl DocTable {
    fn new(store: Arc<Store>, keep: bool) -> Self {
        DocTable { names: DiskDict::new(store.clone(), keep), rows: PagedArray::new(store.clone(), DOC_ROW, keep), fresh: HashMap::new(), store }
    }

    fn restore(store: Arc<Store>, m: &DocMeta, keep: bool) -> Result<Self> {
        let t = DocTable { names: DiskDict::restore(store.clone(), &m.names, keep), rows: PagedArray::restore(store.clone(), &m.rows, keep), fresh: HashMap::new(), store };
        if t.rows.rows() != t.names.len() {
            return Err(Error::Corrupt("snapshot".into(), "document rows differ from names".into()));
        }
        Ok(t)
    }

    fn meta(&self) -> DocMeta {
        DocMeta { names: self.names.meta(), rows: self.rows.meta() }
    }

    fn len(&self) -> usize {
        self.names.len()
    }

    fn set_keep(&mut self, keep: bool) {
        self.names.set_keep(keep);
        self.rows.set_keep(keep);
    }

    fn id_of(&self, name: &str) -> Result<Option<u32>> {
        self.names.get(name.as_bytes())
    }

    /// The document's index, creating its row for a new name.
    fn intern(&mut self, name: &str) -> Result<u32> {
        let before = self.names.len();
        let id = self.names.intern(name.as_bytes())?;
        if id as usize == before {
            let mut row = [0u32; DOC_ROW];
            row[4] = NONE_SET;
            self.rows.push(&row)?;
            self.fresh.insert(id, FreshDoc { name: Some(name.to_string()), name_blob: BlobRef::NONE, acl: NONE_SET, slots: Vec::new(), slots_blob: BlobRef::NONE });
        }
        Ok(id)
    }

    fn load(&self, id: u32) -> Result<FreshDoc> {
        let r = self.rows.row(id as usize)?;
        let slots_blob = BlobRef::from_words(&r[5..9]);
        let slots = if slots_blob.is_none() { Vec::new() } else { decode_u32s(&self.store.read_blob(slots_blob)?) };
        Ok(FreshDoc { name: None, name_blob: BlobRef::from_words(&r[0..4]), acl: r[4], slots, slots_blob })
    }

    fn open(&mut self, id: u32) -> Result<&mut FreshDoc> {
        if !self.fresh.contains_key(&id) {
            let d = self.load(id)?;
            self.fresh.insert(id, d);
        }
        Ok(self.fresh.get_mut(&id).unwrap())
    }

    fn acl(&self, id: u32) -> Result<u32> {
        match self.fresh.get(&id) {
            Some(d) => Ok(d.acl),
            None => Ok(self.rows.row(id as usize)?[4]),
        }
    }

    fn slots(&self, id: u32) -> Result<Vec<u32>> {
        match self.fresh.get(&id) {
            Some(d) => Ok(d.slots.clone()),
            None => Ok(self.load(id)?.slots),
        }
    }

    fn name(&self, id: u32) -> Result<String> {
        let blob = match self.fresh.get(&id) {
            Some(FreshDoc { name: Some(n), .. }) => return Ok(n.clone()),
            Some(d) => d.name_blob,
            None => BlobRef::from_words(&self.rows.row(id as usize)?[0..4]),
        };
        String::from_utf8(self.store.read_blob(blob)?).map_err(|e| Error::Corrupt(format!("name of document {id}"), e.to_string()))
    }

    fn set_slots(&mut self, id: u32, slots: Vec<u32>) -> Result<()> {
        self.open(id)?.slots = slots;
        Ok(())
    }

    fn set_acl(&mut self, id: u32, acl: u32) -> Result<()> {
        self.open(id)?.acl = acl;
        Ok(())
    }

    fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        let mut fresh: Vec<(u32, FreshDoc)> = std::mem::take(&mut self.fresh).into_iter().collect();
        fresh.sort_unstable_by_key(|(id, _)| *id);
        for (id, d) in fresh {
            let name_blob = match (&d.name, d.name_blob.is_none()) {
                (Some(n), true) => cp.blob(n.as_bytes())?,
                _ => d.name_blob,
            };
            cp.release_blob(d.slots_blob);
            let slots_blob = if d.slots.is_empty() { BlobRef::NONE } else { cp.blob(&encode_u32s(&d.slots))? };
            let row = self.rows.row_mut(id as usize)?;
            name_blob.to_words(&mut row[0..4]);
            row[4] = d.acl;
            slots_blob.to_words(&mut row[5..9]);
            row[9] = d.slots.len() as u32;
        }
        // while compacting: the names and slot lists that lie at the end of the file
        self.rows.settle_blobs(cp, &[0, 5], |_| true)?;
        self.names.flush(cp)?;
        self.rows.flush(cp)
    }

    fn resident_bytes(&self) -> usize {
        self.names.resident_bytes() + self.rows.resident_bytes() + self.fresh_bytes()
    }

    fn fresh_bytes(&self) -> usize {
        self.fresh.values().map(|d| d.name.as_ref().map_or(0, String::len) + d.slots.capacity() * 4 + 96).sum::<usize>() + self.names.fresh_bytes()
    }
}

/// Everything a checkpoint records apart from the pages and blobs it references.
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    schema: Schema,
    csn: u64,
    ann_seed: u64,
    docs: DocMeta,
    alive: Bitmap,
    slots: PagedMeta,
    slot_tenant: PagedMeta,
    tenants: Vec<String>,
    tenant_scope: Vec<u32>,
    columns: Vec<ColumnMeta>,
    vectors: PagedMeta,
    q8: Sidecar,
    exact_rerank_rate: f64,
    free: Vec<u32>,
    live_chunks: usize,
    live_docs: usize,
    empty_token_chunks: usize,
    terms: DictMeta,
    term_rows: PagedMeta,
    scopes: Vec<(String, u32)>,
    stats: Vec<ScopeStats>,
    /// Distinct ACL sets (sorted group ids).
    acl_sets: Vec<Vec<u32>>,
    groups: Vec<(String, u32)>,
    group_blobs: Vec<BlobRef>,
    members: Vec<(String, Vec<String>)>,
    ann: IvfMeta,
    pub calibration: Saved,
    pub fusion_profile: Option<String>,
}

/// What E8 added to a space's snapshot; the fields before it keep E7's layout.
#[derive(Default, Serialize, Deserialize)]
pub struct SpaceExtra {
    /// The chunks without a vector and the failed ones among them, as serialized bitmaps
    /// (empty for none).
    novec: Vec<u8>,
    failed: Vec<u8>,
    last_error: Option<String>,
}

/// What E14 added to a space's snapshot.
#[derive(Default, Serialize, Deserialize)]
pub struct SpaceExtra14 {
    layout: Layout,
    /// The rows of the terms where the layout keeps them by size (`Snapshot.term_rows` is
    /// empty then).
    term_rows: Option<SizedMeta>,
}

/// What a snapshot starts with since E8: the spaces that follow and the retrieval indexes.
#[derive(Serialize, Deserialize)]
struct Head {
    spaces: Vec<u32>,
    retrievals: Vec<RetrievalDef>,
}

/// The same since E11, with the generations of the indexes that have several.
#[derive(Serialize, Deserialize)]
struct Head11 {
    spaces: Vec<u32>,
    retrievals: Vec<RetrievalDef>,
    generations: Vec<(String, Generations)>,
}

/// The same since E14, with the names of what a program has to know to read this file that
/// the version alone does not say: `NEEDS_SCHEMA`, `NEEDS_VECTORS`. A program that meets a name it
/// does not know refuses the file, so a later layout needs no new version, and a file that
/// does not use it stays readable by the programs of before.
#[derive(Serialize, Deserialize)]
struct Head14 {
    spaces: Vec<u32>,
    retrievals: Vec<RetrievalDef>,
    generations: Vec<(String, Generations)>,
    needs: Vec<String>,
    /// The tables may hold long rows as they were written before E14, whole in their blobs
    /// (`table`): the file was written by such a version and has not been through a
    /// `VACUUM` since.
    whole_rows: bool,
}

/// Behind the tables lies what they declare beyond columns, keys and indexes, and the views,
/// triggers and settings (`SchemaMeta`); or a column has a type that came with these.
const NEEDS_SCHEMA: &str = "schema";
/// Behind that lie the arrays of the vectors that tables keep apart from their rows (see
/// `vectors`).
const NEEDS_VECTORS: &str = "vectors";

/// A snapshot of any readable version, decoded.
pub struct Decoded {
    whole_rows: bool,
    schema: SchemaMeta,
    vectors: VectorsMeta,
    spaces: Vec<(u32, Snapshot, SpaceExtra, SpaceExtra14)>,
    tables: TablesMeta,
    retrievals: Vec<RetrievalDef>,
    generations: Vec<(String, Generations)>,
}

/// One retrieval space: the chunks of its documents with their postings, statistics,
/// attribute columns, ACL bitmaps, vectors and approximate index. Space 0 is the one the
/// document API writes; every retrieval index over a table has one of its own.
pub struct Space {
    pub schema: Schema,
    /// 0 for the documents' space, the id of its retrieval index otherwise.
    pub id: u32,
    pub csn: u64,
    ann_seed: u64,
    store: Arc<Store>,
    keep: bool,
    docs: DocTable,
    // chunk slots; a dead slot is recycled through `free` after the next checkpoint
    alive: Bitmap,
    /// Per slot: document, version, ordinal, length, flags and the address of its blob.
    slots: PagedArray<u32>,
    slot_tenant: PagedArray<u32>,
    tenants: Dict,
    /// The statistics scope of each tenant id.
    tenant_scope: Vec<u32>,
    columns: Vec<Column>,
    /// Chunks whose terms and text are not written yet, each as the checkpoint will write it
    /// (`ChunkBlob::encode_parts`). They were kept as they are used, every term in eight bytes:
    /// some 3 KiB for a passage of 435 characters where its blob has 0.6 beside the text, and
    /// of what a load of such passages left in memory until its checkpoint, a sixth.
    fresh: FastMap<u32, Box<[u8]>>,
    /// Room to sort a chunk's terms in while its blob is made.
    blob_ids: Vec<u32>,
    /// Blobs of removed chunks, released by the next checkpoint.
    released: Vec<BlobRef>,
    vectors: Vectors,
    /// The int8 copy of `vectors` with its deterministic bounds (see `int8`).
    q8: Quantized,
    /// Moving average of the share of eligible chunks exact scans re-rank in f32 (f64 bits),
    /// for the cost model.
    exact_rerank_rate: AtomicU64,
    free: Vec<u32>,
    free_pending: Vec<u32>,
    live_chunks: usize,
    live_docs: usize,
    empty_token_chunks: usize,
    // lexical
    terms: DiskDict,
    /// Per term id: its row (see `lexical::META_ROW`).
    term_rows: TermRows,
    /// How this space writes what E14 changed.
    layout: Layout,
    /// Terms changed since the last checkpoint. Each in a box: the table is as large as its
    /// fullest moment asks for and twice that while it grows, and a term is 240 bytes.
    open: FastMap<u32, Box<Postings>>,
    /// The changes of the commit being applied, in the order they were made; `settle` applies
    /// them, each term's together.
    pending: Vec<Pending>,
    pending_scratch: Vec<Pending>,
    /// The chunks those changes belong to.
    pending_chunks: Vec<PendingChunk>,
    /// Room for the terms of the chunk being added.
    chunk_terms: Vec<(u32, u32)>,
    /// Terms loaded by queries, decoded, kept until they change: all of them without a
    /// budget, up to `warm_cap` bytes of them under one (a query's common terms are the
    /// long runs, and the same ones in query after query).
    warm: Mutex<Warm>,
    warm_cap: usize,
    scope_ids: HashMap<String, u32>,
    stats: Vec<ScopeStats>,
    // ACL: the distinct sets of group ids; a document's set is in its row
    acl_sets: Vec<Vec<u32>>,
    acl_set_ids: HashMap<Vec<u32>, u32>,
    group_ids: HashMap<String, u32>,
    group_names: Vec<String>,
    /// Live slots each group may see, with the blob of each as last written.
    group_slots: Vec<RoaringBitmap>,
    group_blobs: Vec<BlobRef>,
    group_dirty: Vec<bool>,
    /// Shared by every space of the database.
    members: Arc<Members>,
    pub ann: Ivf,
    /// How this space's texts and queries become terms.
    pub analyzer: Analyzer,
    /// Live chunks stored without a vector: waiting for their embedding, or (`failed`) given up
    /// on until asked again. They are found by their text and never by a vector.
    novec: RoaringBitmap,
    failed: RoaringBitmap,
    /// Why the chunks marked as failed last were: kept while any chunk is marked. (It was
    /// once dropped by the next batch the model embedded, so an index said "130 failed"
    /// and no longer why.)
    pub last_error: Option<String>,
    /// What background searches measured about this space's approximate searches.
    pub calib: Arc<Mutex<Calibration>>,
    /// The fusion profile as written and as parsed.
    pub profile: Option<(String, FusionProfile)>,
}

/// Under a memory budget, the bytes of decoded runs a space keeps for its queries unless the
/// database sets another share of its budget (`State::set_warm_cap`).
const WARM_DEFAULT: usize = 1 << 20;

/// One change a commit makes to a term and has not applied yet: a posting of the frequency
/// `tf` for the chunk at `chunk` of `Space::pending_chunks`, or with frequency 0 the end of
/// that chunk's posting. Eight bytes: what all the postings of a chunk have in common (its
/// slot, its length, its statistics scope) is kept once for the chunk. As a term with its
/// whole posting an entry took 16, and a commit of 5,000 passages 32 MiB in them and in the
/// room they are sorted in.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Pending {
    term: u32,
    tf: u16,
    chunk: u16,
}

/// A chunk whose changes are pending: `len` is 0 when the chunk is being removed.
#[derive(Clone, Copy)]
struct PendingChunk {
    slot: u32,
    scope: u32,
    len: u16,
}

/// Pending changes a commit may gather before they are applied (8 bytes each), unless it
/// gathers them for 65,536 chunks first.
const SETTLE_AT: usize = 1 << 20;

/// The pending changes whose buffers a space keeps from one commit to the next (8 bytes
/// each, and as many again to sort them in): those of a commit of some dozens of chunks, so
/// that single rows do not allocate them every time. What a larger commit gathered its
/// changes in goes back when the commit is done. (Buffers of up to two million entries of
/// 16 bytes were kept once: a database that had taken 5,000 passages in one commit held 46
/// MiB for that index for as long as it was open, out of its memory budget.)
const SETTLE_KEEP: usize = 1 << 14;

/// Sort a commit's pending changes by term, keeping the order within each term: a radix sort
/// over the term number, 11 bits a pass (two passes for up to four million terms), which for
/// the million entries of a large commit is several times faster than a comparison sort.
fn sort_by_term(v: &mut Vec<Pending>, scratch: &mut Vec<Pending>) {
    const BITS: u32 = 11;
    if v.len() < 4096 {
        v.sort_by_key(|e| e.term);
        return;
    }
    let max = v.iter().map(|e| e.term).max().unwrap_or(0);
    let passes = (32 - max.leading_zeros()).div_ceil(BITS).max(1);
    scratch.clear();
    scratch.resize(v.len(), Pending::default());
    for pass in 0..passes {
        let shift = pass * BITS;
        let mut starts = [0usize; 1 << BITS];
        for e in v.iter() {
            starts[(e.term >> shift) as usize & ((1 << BITS) - 1)] += 1;
        }
        let mut at = 0;
        for s in starts.iter_mut() {
            let n = *s;
            *s = at;
            at += n;
        }
        for e in v.iter() {
            let d = (e.term >> shift) as usize & ((1 << BITS) - 1);
            scratch[starts[d]] = *e;
            starts[d] += 1;
        }
        std::mem::swap(v, scratch);
    }
}

/// Call `f` with (first slot, values) for every page of a one-element-row array.
fn pages_of<T: Pod>(a: &PagedArray<T>, f: &mut dyn FnMut(usize, &[T])) -> Result<()> {
    let per = a.rows_per_page();
    for p in 0..a.pages() {
        let page = a.page_seq(p)?;
        f(p * per, &page);
    }
    Ok(())
}

/// The chunk id of a slot from the tables alone (so the approximate index can take it while
/// the rest of the state is borrowed). An unreadable slot gets a placeholder: the store has
/// poisoned itself by then.
fn chunk_id_of(docs: &DocTable, slots: &PagedArray<u32>, s: u32) -> String {
    let (doc, version, ordinal) = match slots.row(s as usize) {
        Ok(r) => (r[0], (r[1] as u64 | ((r[2] as u64) << 32)) as i64, r[3]),
        Err(_) => return format!("?#{s}"),
    };
    let name = docs.name(doc).unwrap_or_else(|_| "?".into());
    crate::model::chunk_id(&name, version, ordinal)
}

impl Columns for Space {
    fn slots(&self) -> usize {
        self.alive.len()
    }

    fn int_pages(&self, field: usize, f: &mut dyn FnMut(usize, &[i64])) -> Result<bool> {
        match self.columns.get(field) {
            Some(Column::Int(a)) => {
                pages_of(a, f)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn text_dict(&self, field: usize) -> Option<&[String]> {
        if field == TENANT {
            return Some(&self.tenants.values);
        }
        match self.columns.get(field) {
            Some(Column::Text(_, d)) => Some(&d.values),
            _ => None,
        }
    }

    fn text_pages(&self, field: usize, f: &mut dyn FnMut(usize, &[u32])) -> Result<bool> {
        let a = if field == TENANT {
            &self.slot_tenant
        } else {
            match self.columns.get(field) {
                Some(Column::Text(a, _)) => a,
                _ => return Ok(false),
            }
        };
        pages_of(a, f)?;
        Ok(true)
    }

    fn eval_rows(&self, f: &Filter) -> Result<Bitmap> {
        let n = self.alive.len();
        let mut b = Bitmap::new(n);
        for i in 0..n {
            let (attrs, tenant) = self.slot_attrs(i as u32)?;
            if f.eval(&attrs, &tenant) {
                b.set(i);
            }
        }
        Ok(b)
    }
}

impl Space {
    pub fn new(schema: Schema, ann_seed: u64, store: Arc<Store>, keep: bool, layout: Layout) -> Result<Self> {
        let columns = schema
            .attrs
            .iter()
            .map(|(_, kind)| match kind {
                AttrType::Int => Column::Int(PagedArray::new(store.clone(), 1, keep)),
                AttrType::Text => Column::Text(PagedArray::new(store.clone(), 1, keep), Dict::default()),
            })
            .collect();
        let analyzer = Analyzer::by_name(&schema.analyzer)?;
        // a space without vectors (dimension 0) keeps one unused float per chunk
        let width = schema.dim.max(1);
        let ann = Ivf::new(width, ann_seed, store.clone(), keep);
        let q8 = Quantized::new(width, store.clone(), keep);
        let vectors = Vectors::Own(PagedArray::new(store.clone(), width, keep));
        Ok(Space {
            schema,
            id: 0,
            csn: 0,
            ann_seed,
            keep,
            docs: DocTable::new(store.clone(), keep),
            alive: Bitmap::new(0),
            slots: PagedArray::new(store.clone(), SLOT_ROW, keep),
            slot_tenant: PagedArray::new(store.clone(), 1, keep),
            tenants: Dict::default(),
            tenant_scope: Vec::new(),
            columns,
            fresh: FastMap::default(),
            released: Vec::new(),
            vectors,
            q8,
            exact_rerank_rate: AtomicU64::new(INITIAL_EXACT_RERANK_RATE.to_bits()),
            free: Vec::new(),
            free_pending: Vec::new(),
            live_chunks: 0,
            live_docs: 0,
            empty_token_chunks: 0,
            terms: DiskDict::new(store.clone(), keep),
            term_rows: TermRows::new(&store, keep, layout.sized_term_rows),
            layout,
            open: FastMap::default(),
            blob_ids: Vec::new(),
            pending: Vec::new(),
            pending_scratch: Vec::new(),
            pending_chunks: Vec::new(),
            chunk_terms: Vec::new(),
            warm: Mutex::new(Warm::default()),
            warm_cap: if keep { usize::MAX } else { WARM_DEFAULT },
            scope_ids: HashMap::new(),
            stats: Vec::new(),
            acl_sets: Vec::new(),
            acl_set_ids: HashMap::new(),
            group_ids: HashMap::new(),
            group_names: Vec::new(),
            group_slots: Vec::new(),
            group_blobs: Vec::new(),
            group_dirty: Vec::new(),
            members: Arc::new(Members::new()),
            ann,
            analyzer,
            novec: RoaringBitmap::new(),
            failed: RoaringBitmap::new(),
            last_error: None,
            calib: Arc::new(Mutex::new(Calibration::default())),
            profile: None,
            store,
        })
    }

    /// Floats stored per chunk: the dimension, or 1 in a space without vectors.
    fn width(&self) -> usize {
        self.schema.dim.max(1)
    }

    /// The state a checkpoint recorded. `of_rows`: its vectors are those of a table, by
    /// these numbers.
    pub fn restore(s: Snapshot, x: SpaceExtra, x14: SpaceExtra14, of_rows: Option<(PagedMeta, Shared)>, store: Arc<Store>, keep: bool) -> Result<Self> {
        if x14.layout.chunk_blobs > Layout::E14.chunk_blobs {
            return Err(Error::Invalid("this file holds chunks written by a newer Qsql; open it with the version that wrote it, or a newer one".into()));
        }
        if x14.layout.sized_term_rows != x14.term_rows.as_ref().is_some_and(TermRows::valid) {
            return Err(Error::Corrupt("snapshot".into(), "the rows of the terms are not as the space's layout has them".into()));
        }
        let mut st = Space::new(s.schema, s.ann_seed, store.clone(), keep, x14.layout)?;
        let width = st.width();
        st.csn = s.csn;
        st.docs = DocTable::restore(store.clone(), &s.docs, keep)?;
        st.alive = s.alive;
        st.slots = PagedArray::restore(store.clone(), &s.slots, keep);
        st.slot_tenant = PagedArray::restore(store.clone(), &s.slot_tenant, keep);
        st.tenants = Dict::from_values(s.tenants);
        st.tenant_scope = s.tenant_scope;
        st.columns = s
            .columns
            .into_iter()
            .map(|c| match c {
                ColumnMeta::Int(m) => Column::Int(PagedArray::restore(store.clone(), &m, keep)),
                ColumnMeta::Text(m, values) => Column::Text(PagedArray::restore(store.clone(), &m, keep), Dict::from_values(values)),
            })
            .collect();
        st.vectors = match of_rows {
            Some((numbers, rows)) => Vectors::OfRows { numbers: PagedArray::restore(store.clone(), &numbers, keep), rows },
            None => Vectors::Own(PagedArray::restore(store.clone(), &s.vectors, keep)),
        };
        st.q8 = Quantized::restore(width, store.clone(), keep, s.q8);
        st.exact_rerank_rate = AtomicU64::new(s.exact_rerank_rate.to_bits());
        st.free = s.free;
        st.live_chunks = s.live_chunks;
        st.live_docs = s.live_docs;
        st.empty_token_chunks = s.empty_token_chunks;
        st.terms = DiskDict::restore(store.clone(), &s.terms, keep);
        st.term_rows = TermRows::restore(&store, &s.term_rows, x14.term_rows.as_ref(), keep);
        st.scope_ids = s.scopes.into_iter().collect();
        st.stats = s.stats;
        st.acl_sets = s.acl_sets;
        st.acl_set_ids = st.acl_sets.iter().enumerate().map(|(i, g)| (g.clone(), i as u32)).collect();
        st.group_ids = s.groups.into_iter().collect();
        st.group_names = vec![String::new(); st.group_ids.len()];
        for (g, &i) in &st.group_ids {
            st.group_names[i as usize] = g.clone();
        }
        if s.group_blobs.len() != st.group_ids.len() {
            return Err(Error::Corrupt("snapshot".into(), "group bitmaps differ from groups".into()));
        }
        st.group_slots = Vec::with_capacity(s.group_blobs.len());
        for &b in &s.group_blobs {
            let bytes = store.read_blob(b)?;
            st.group_slots.push(RoaringBitmap::deserialize_from(&bytes[..]).map_err(|e| Error::Corrupt("acl bitmap".into(), e.to_string()))?);
        }
        st.group_blobs = s.group_blobs;
        st.group_dirty = vec![false; st.group_slots.len()];
        st.members = Arc::new(s.members.into_iter().map(|(p, g)| (p, g.into_iter().collect())).collect());
        st.ann = Ivf::restore(width, s.ann_seed, store.clone(), keep, s.ann);
        st.calib.lock().unwrap().import(s.calibration);
        st.profile = match s.fusion_profile {
            Some(json) => {
                let parsed = FusionProfile::parse(&json).map_err(|e| Error::Corrupt("snapshot".into(), format!("fusion profile: {e}")))?;
                Some((json, parsed))
            }
            None => None,
        };
        let bitmap = |bytes: &[u8]| -> Result<RoaringBitmap> {
            if bytes.is_empty() {
                return Ok(RoaringBitmap::new());
            }
            RoaringBitmap::deserialize_from(bytes).map_err(|e| Error::Corrupt("snapshot".into(), format!("chunks without a vector: {e}")))
        };
        st.novec = bitmap(&x.novec)?;
        st.failed = bitmap(&x.failed)?;
        st.last_error = x.last_error;
        st.free.shrink_to_fit();
        let n = st.alive.len();
        let column_rows = st.columns.iter().map(|c| match c {
            Column::Int(a) => a.rows(),
            Column::Text(a, _) => a.rows(),
        });
        if st.slots.rows() != n || st.slot_tenant.rows() != n || column_rows.into_iter().any(|r| r != n) || st.vectors.slots() != n || st.q8.slots() != n {
            return Err(Error::Corrupt("snapshot".into(), "column lengths differ".into()));
        }
        if st.term_rows.rows() != st.terms.len() {
            return Err(Error::Corrupt("snapshot".into(), "term rows differ from the vocabulary".into()));
        }
        if st.tenant_scope.len() != st.tenants.values.len() {
            return Err(Error::Corrupt("snapshot".into(), "tenant scopes differ from tenants".into()));
        }
        Ok(st)
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Bring a space laid out as before E14 to `layout`, within this checkpoint, which then
    /// records it so: the rows of the terms go into arrays by their size, and every chunk's
    /// blob is written again in the shorter form (the old ones go with the checkpoint); `place`
    /// gives the place of a chunk's text in its row's, by document and ordinal. The
    /// runs of the terms, the vectors and everything else stay where they are. Under a
    /// memory budget what has been rewritten is written out as it goes.
    fn to_layout(&mut self, cp: &mut Checkpoint<'_>, layout: Layout, place: &mut dyn FnMut(&str, u32, &str) -> Result<Option<(u32, u32)>>) -> Result<()> {
        if self.layout == layout {
            return Ok(());
        }
        if layout.sized_term_rows && !self.term_rows.sized() {
            let store = self.store.clone();
            self.term_rows.to_sized(cp, &store, self.keep)?;
        }
        if layout.chunk_blobs != self.layout.chunk_blobs {
            let mut again = |sp: &Space, s: usize, bytes: &[u8]| {
                let blob = ChunkBlob::decode(bytes, sp.layout).ok_or_else(|| Error::Corrupt(format!("chunk blob of slot {s}"), "it does not decode".into()))?;
                let (text, at) = match blob.text {
                    ChunkText::Here(text) if sp.alive.get(s) => {
                        let m = sp.slot_meta(s as u32)?;
                        let at = place(&sp.docs.name(m.doc)?, m.ordinal, &text)?;
                        (text, at)
                    }
                    ChunkText::Here(text) => (text, None),
                    ChunkText::At(from, len) => (String::new(), Some((from, len))),
                };
                ChunkBlob::encode_parts(&blob.terms, &text, at, layout, &mut Vec::new())
            };
            let per_page = self.slots.rows_per_page();
            for s in 0..self.slots.rows() {
                let r = BlobRef::from_words(&self.slots.row(s)?[6..10]);
                if !r.is_none() {
                    let blob = again(self, s, &self.store.read_blob(r)?)?;
                    let new = cp.blob(&blob)?;
                    new.to_words(&mut self.slots.row_mut(s)?[6..10]);
                    cp.release_blob(r);
                }
                if !self.keep && (s + 1) % (per_page * 64) == 0 {
                    self.slots.flush_below(cp, (s + 1) / per_page)?;
                }
            }
            // and the chunks this checkpoint writes for the first time
            let mut fresh = std::mem::take(&mut self.fresh);
            for (&s, bytes) in fresh.iter_mut() {
                *bytes = again(self, s as usize, bytes)?.into_boxed_slice();
            }
            self.fresh = fresh;
        }
        self.layout = layout;
        Ok(())
    }

    /// Have the space refer to the vectors of the table's rows from here on; what `numbers`
    /// gives is the number of each document's. (Every chunk of an index over a column of
    /// vectors is a whole row.) Its own go back to the store with the checkpoint.
    fn refer_to_rows(&mut self, cp: &mut Checkpoint<'_>, rows: Shared, number: &dyn Fn(&str) -> Result<Option<u32>>) -> Result<()> {
        let mut to = Vectors::of_rows(self.store.clone(), rows, self.keep);
        let own = self.vectors.reader();
        for s in 0..self.vectors.slots() {
            let (mut n, mut v) = (NONE, None);
            if self.alive.get(s) && !self.novec.contains(s as u32) {
                let name = self.docs.name(self.slot_meta(s as u32)?.doc)?;
                n = number(&name)?.ok_or_else(|| Error::Corrupt(format!("retrieval space {}", self.id), format!("the row {name} has no vector, and its chunk has one")))?;
                v = Some(own.row(s)?);
            }
            to.put(s, v.as_deref().unwrap_or_default(), n)?;
        }
        drop(own);
        std::mem::replace(&mut self.vectors, to).release(cp);
        Ok(())
    }

    /// Write every changed page, run, body, row and chunk through the checkpoint and return
    /// what the checkpoint records of the rest. Freed slots become reusable.
    pub fn checkpoint(&mut self, cp: &mut Checkpoint<'_>) -> Result<(Snapshot, SpaceExtra, SpaceExtra14)> {
        let calibration: Saved = self.calib.lock().unwrap().export();
        let fusion_profile = self.profile.as_ref().map(|(j, _)| j.clone());
        self.vectors.flush(cp)?;
        self.q8.flush(cp)?;
        for blob in self.released.drain(..) {
            cp.release_blob(blob);
        }
        let chunks = span(P::CpChunks);
        let mut fresh: Vec<(u32, Box<[u8]>)> = std::mem::take(&mut self.fresh).into_iter().collect();
        fresh.sort_by_key(|(s, _)| *s);
        for (s, blob) in fresh {
            if self.alive.get(s as usize) {
                let r = cp.blob(&blob)?;
                r.to_words(&mut self.slots.row_mut(s as usize)?[6..10]);
            }
        }
        drop(chunks);
        let runs = span(P::CpTerms);
        self.settle()?;
        // in term order, so what the checkpoint writes does not depend on the table's layout
        let mut open = std::mem::take(&mut self.open);
        let mut changed: Vec<u32> = open.keys().copied().collect();
        changed.sort_unstable();
        let warm = self.warm.get_mut().unwrap();
        for t in changed {
            let mut p = open.remove(&t).expect("listed above");
            p.flush(&self.store, cp)?;
            self.term_rows.update(t as usize, |row| p.to_row(row))?;
            // a term queries ask for stays decoded for them (E12): before, the first query
            // after a checkpoint read every changed term of its own again
            if let Some(l) = p.at_rest(!self.keep) {
                warm.insert(t, &Arc::new(l), self.warm_cap);
            }
        }
        drop(runs);
        if cp.compacting() {
            self.settle_blobs(cp)?;
        }
        {
            let _p = span(P::CpTermRows);
            self.term_rows.flush(cp)?;
        }
        {
            let _p = span(P::CpDict);
            self.terms.flush(cp)?;
        }
        {
            let _p = span(P::CpDocs);
            self.docs.flush(cp)?;
        }
        let _columns = span(P::CpColumns);
        self.slots.flush(cp)?;
        self.slot_tenant.flush(cp)?;
        for c in &mut self.columns {
            match c {
                Column::Int(a) => a.flush(cp)?,
                Column::Text(a, _) => a.flush(cp)?,
            }
        }
        self.ann.flush(cp)?;
        for g in 0..self.group_slots.len() {
            if !self.group_dirty[g] {
                continue;
            }
            let mut out = Vec::new();
            self.group_slots[g].serialize_into(&mut out).map_err(|e| Error::Storage(e.to_string()))?;
            let new = cp.blob(&out)?;
            cp.release_blob(self.group_blobs[g]);
            self.group_blobs[g] = new;
            self.group_dirty[g] = false;
        }
        self.free.append(&mut self.free_pending);
        let (term_rows, sized_term_rows) = self.term_rows.meta();
        let snap = Snapshot {
            schema: self.schema.clone(),
            csn: self.csn,
            ann_seed: self.ann_seed,
            docs: self.docs.meta(),
            alive: self.alive.clone(),
            slots: self.slots.meta(),
            slot_tenant: self.slot_tenant.meta(),
            tenants: self.tenants.values.clone(),
            tenant_scope: self.tenant_scope.clone(),
            columns: self
                .columns
                .iter()
                .map(|c| match c {
                    Column::Int(a) => ColumnMeta::Int(a.meta()),
                    Column::Text(a, d) => ColumnMeta::Text(a.meta(), d.values.clone()),
                })
                .collect(),
            vectors: self.vectors.meta(self.width()).0,
            q8: self.q8.sidecar(),
            exact_rerank_rate: load_rate(&self.exact_rerank_rate),
            free: self.free.clone(),
            live_chunks: self.live_chunks,
            live_docs: self.live_docs,
            empty_token_chunks: self.empty_token_chunks,
            terms: self.terms.meta(),
            term_rows,
            scopes: self.scope_ids.iter().map(|(s, &i)| (s.clone(), i)).collect(),
            stats: self.stats.clone(),
            acl_sets: self.acl_sets.clone(),
            groups: self.group_ids.iter().map(|(g, &i)| (g.clone(), i)).collect(),
            group_blobs: self.group_blobs.clone(),
            members: self.members.iter().map(|(p, g)| (p.clone(), g.iter().cloned().collect())).collect(),
            ann: self.ann.meta(),
            calibration,
            fusion_profile,
        };
        let bytes = |b: &RoaringBitmap| -> Result<Vec<u8>> {
            let mut out = Vec::new();
            if !b.is_empty() {
                b.serialize_into(&mut out).map_err(|e| Error::Storage(e.to_string()))?;
            }
            Ok(out)
        };
        let extra = SpaceExtra { novec: bytes(&self.novec)?, failed: bytes(&self.failed)?, last_error: self.last_error.clone() };
        Ok((snap, extra, SpaceExtra14 { layout: self.layout, term_rows: sized_term_rows }))
    }

    /// While compacting: the chunks, the runs of the terms and the group lists that lie at the
    /// end of the file are written lower down and their rows changed to say where (the
    /// documents' names and the partitions of the vector index move in their own flush).
    /// Called once the changed terms are in their rows, before the rows are written.
    fn settle_blobs(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        self.slots.settle_blobs(cp, &[6], |_| true)?;
        let moved = self.term_rows.settle_blobs(cp)?;
        if moved > 0 {
            // what queries keep of a term says where its runs were
            *self.warm.get_mut().unwrap() = Warm::default();
        }
        for g in 0..self.group_blobs.len() {
            self.group_blobs[g] = cp.settle_blob(self.group_blobs[g])?;
        }
        Ok(())
    }

    /// Give everything the space holds in the file back to the store: its index was dropped.
    /// The rows as last checkpointed name every blob the file holds for it.
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for blob in self.released.drain(..) {
            cp.release_blob(blob);
        }
        for s in 0..self.slots.rows() {
            cp.release_blob(BlobRef::from_words(&self.slots.row(s)?[6..10]));
        }
        for d in 0..self.docs.rows.rows() {
            let r = self.docs.rows.row(d)?;
            cp.release_blob(BlobRef::from_words(&r[0..4]));
            cp.release_blob(BlobRef::from_words(&r[5..9]));
        }
        for t in 0..self.term_rows.rows() {
            Postings::from_row(&self.store, &self.term_rows.row(t)?)?.release(cp);
        }
        self.ann.release(cp);
        for b in self.group_blobs.drain(..) {
            cp.release_blob(b);
        }
        self.vectors.release(cp);
        self.q8.release(cp);
        self.slots.release(cp);
        self.slot_tenant.release(cp);
        for c in &mut self.columns {
            match c {
                Column::Int(a) => a.release(cp),
                Column::Text(a, _) => a.release(cp),
            }
        }
        self.docs.rows.release(cp);
        self.docs.names.release(cp);
        self.term_rows.release(cp);
        self.terms.release(cp);
        Ok(())
    }

    /// Where the space's bytes in the file are, as of the last checkpoint: (what, bytes,
    /// items).
    pub fn storage(&self) -> Result<Vec<(String, u64, u64)>> {
        let page = crate::store::PAGE as u64;
        let mut out: Vec<(String, u64, u64)> = Vec::new();
        const EDGES: [u32; 6] = [1, 3, 15, 255, 4095, u32::MAX];
        const NAMES: [&str; 6] = ["1 posting", "2-3 postings", "4-15", "16-255", "256-4095", "4096 or more"];
        let mut by = [(0u64, 0u64, 0u64); 6];
        for t in 0..self.term_rows.rows() {
            let r = self.term_rows.row(t)?;
            let (n, bytes) = Postings::row_summary(&r);
            let b = EDGES.iter().position(|&e| n <= e).unwrap_or(5);
            by[b].0 += 1;
            by[b].1 += n as u64;
            by[b].2 += bytes;
        }
        for (i, (terms, postings, bytes)) in by.iter().enumerate() {
            out.push((format!("posting runs: {terms} terms with {}", NAMES[i]), *bytes, *postings));
        }
        out.push(("term rows".into(), self.term_rows.pages() as u64 * page, self.term_rows.rows() as u64));
        out.push(("term dictionary".into(), self.terms.pages() as u64 * page, self.terms.len() as u64));
        let (mut text, mut blobs, mut n) = (0u64, 0u64, 0u64);
        for s in 0..self.slots.rows() {
            let len = self.slots.row(s)?[8] as u64;
            if !self.alive.get(s) || len == 0 {
                continue;
            }
            n += 1;
            blobs += len;
            if let ChunkText::Here(t) = self.chunk_blob(s as u32)?.text {
                text += t.len() as u64;
            }
        }
        out.push(("chunks: text".into(), text, n));
        out.push(("chunks: term lists (for removing a chunk)".into(), blobs.saturating_sub(text), n));
        let mut columns = self.slots.pages() + self.slot_tenant.pages();
        for c in &self.columns {
            columns += match c {
                Column::Int(a) => a.pages(),
                Column::Text(a, _) => a.pages(),
            };
        }
        out.push(("chunk rows and filter columns".into(), columns as u64 * page, self.slots.rows() as u64));
        let what = if self.vectors.are_of_rows() { "vectors: their numbers in the table" } else { "vectors (f32)" };
        out.push((what.into(), self.vectors.pages() as u64 * page, self.vectors.slots() as u64));
        out.push(("vectors (int8 copy)".into(), self.q8.page_bytes() as u64, 0));
        let (mut names, mut slot_lists) = (0u64, 0u64);
        for d in 0..self.docs.rows.rows() {
            let r = self.docs.rows.row(d)?;
            names += r[2] as u64;
            slot_lists += r[7] as u64;
        }
        out.push(("documents: names (dictionary and by number)".into(), self.docs.names.pages() as u64 * page + names, self.docs.len() as u64));
        out.push(("documents: rows and chunk lists".into(), self.docs.rows.pages() as u64 * page + slot_lists, self.docs.len() as u64));
        let groups: u64 = self.group_blobs.iter().map(|b| b.len as u64).sum();
        if groups > 0 {
            out.push(("ACL bitmaps".into(), groups, self.group_blobs.len() as u64));
        }
        Ok(out)
    }

    /// Switch between keeping loaded pages, runs and rows in memory (no budget) and reading
    /// them through the pool.
    #[allow(dead_code)]
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        self.docs.set_keep(keep);
        self.slots.set_keep(keep);
        self.slot_tenant.set_keep(keep);
        for c in &mut self.columns {
            match c {
                Column::Int(a) => a.set_keep(keep),
                Column::Text(a, _) => a.set_keep(keep),
            }
        }
        self.vectors.set_keep(keep);
        self.q8.set_keep(keep);
        self.terms.set_keep(keep);
        self.term_rows.set_keep(keep);
        self.ann.set_keep(keep);
        if !keep {
            *self.warm.lock().unwrap() = Warm::default();
            self.warm_cap = self.warm_cap.min(WARM_DEFAULT);
        } else {
            self.warm_cap = usize::MAX;
        }
    }

    fn column_pages(&self) -> usize {
        self.columns
            .iter()
            .map(|c| match c {
                Column::Int(a) => a.resident_bytes(),
                Column::Text(a, d) => a.resident_bytes() + d.bytes(),
            })
            .sum()
    }

    /// The same, estimated from the structures' sizes (for comparison in status).
    pub fn estimated_resident_bytes(&self) -> usize {
        let fresh: usize = self.fresh.values().map(|b| b.len() + 64).sum();
        let open: usize = self.open.values().map(|p| p.resident_bytes()).sum::<usize>() + self.open.len() * (std::mem::size_of::<Postings>() + 32);
        let warm: usize = self.warm.lock().unwrap().bytes;
        let groups: usize = self.group_slots.iter().map(|b| b.serialized_size()).sum();
        let members: usize = self.members.iter().map(|(p, g)| p.len() + g.iter().map(|x| x.len() + 32).sum::<usize>() + 64).sum();
        self.alive.len() / 8
            + (self.free.len() + self.free_pending.len()) * 4
            + (self.pending.capacity() + self.pending_scratch.capacity()) * std::mem::size_of::<Pending>()
            + self.pending_chunks.capacity() * std::mem::size_of::<PendingChunk>()
            + self.docs.resident_bytes()
            + self.slots.resident_bytes()
            + self.slot_tenant.resident_bytes()
            + self.tenants.bytes()
            + self.column_pages()
            + fresh
            + self.terms.resident_bytes()
            + self.term_rows.resident_bytes()
            + open
            + warm
            + self.stats.len() * 16
            + self.acl_sets.iter().map(|s| s.len() * 4 + 32).sum::<usize>()
            + groups
            + members
            + self.vectors.resident_bytes()
            + self.q8.resident_bytes()
            + self.ann.resident_bytes()
    }

    /// Bytes held only until the next checkpoint: fresh chunks and documents, changed terms,
    /// dirty pages and rows.
    pub fn dirty_bytes(&self) -> usize {
        let fresh: usize = self.fresh.values().map(|b| b.len() + 64).sum();
        let open: usize = self.open.values().map(|p| p.resident_bytes()).sum();
        let pages = if self.keep {
            0
        } else {
            self.docs.resident_bytes() + self.slots.resident_bytes() + self.slot_tenant.resident_bytes() + self.column_pages() + self.terms.resident_bytes() + self.term_rows.resident_bytes() + self.vectors.resident_bytes() + self.q8.page_bytes()
        };
        fresh + open + self.docs.fresh_bytes() + self.terms.fresh_bytes() + self.ann.row_bytes() + pages
    }

    pub fn docs(&self) -> usize {
        self.live_docs
    }

    pub fn chunks(&self) -> usize {
        self.live_chunks
    }

    /// Distinct terms ever indexed.
    pub fn terms(&self) -> usize {
        self.terms.len()
    }

    /// Live chunks whose non-empty text produced no terms (spec AT-6: warn and count).
    pub fn empty_token_chunks(&self) -> usize {
        self.empty_token_chunks
    }

    fn scope_of(&mut self, tenant: &str) -> u32 {
        let key = match self.schema.stats_scope {
            StatsScope::Tenant => tenant,
            StatsScope::Global => "",
        };
        if let Some(&id) = self.scope_ids.get(key) {
            return id;
        }
        let id = self.stats.len() as u32;
        self.scope_ids.insert(key.to_string(), id);
        self.stats.push(ScopeStats::default());
        id
    }

    fn tenant_id(&mut self, tenant: &str) -> u32 {
        let before = self.tenants.values.len();
        let id = self.tenants.id(tenant);
        if id as usize == before {
            let scope = self.scope_of(tenant);
            self.tenant_scope.push(scope);
        }
        id
    }

    fn group_id(&mut self, g: &str) -> u32 {
        if let Some(&id) = self.group_ids.get(g) {
            return id;
        }
        let id = self.group_slots.len() as u32;
        self.group_ids.insert(g.to_string(), id);
        self.group_names.push(g.to_string());
        self.group_slots.push(RoaringBitmap::new());
        self.group_blobs.push(BlobRef::NONE);
        self.group_dirty.push(true);
        id
    }

    /// The ACL set (group ids) of a document, empty when none.
    fn acl_of(&self, doc_idx: u32) -> Result<Vec<u32>> {
        let set = self.docs.acl(doc_idx)?;
        Ok(if set == NONE_SET { Vec::new() } else { self.acl_sets[set as usize].clone() })
    }

    fn acl_set_id(&mut self, groups: Vec<u32>) -> u32 {
        if let Some(&id) = self.acl_set_ids.get(&groups) {
            return id;
        }
        let id = self.acl_sets.len() as u32;
        self.acl_sets.push(groups.clone());
        self.acl_set_ids.insert(groups, id);
        id
    }

    fn slot_meta(&self, s: u32) -> Result<SlotMeta> {
        let r = self.slots.row(s as usize)?;
        Ok(SlotMeta { doc: r[0], version: (r[1] as u64 | ((r[2] as u64) << 32)) as i64, ordinal: r[3], len: r[4], text_empty: r[5] & 1 != 0, blob: BlobRef::from_words(&r[6..10]) })
    }

    fn tenant_of(&self, s: u32) -> Result<u32> {
        Ok(self.slot_tenant.row(s as usize)?[0])
    }

    fn chunk_blob(&self, s: u32) -> Result<ChunkBlob> {
        let corrupt = || Error::Corrupt(format!("chunk blob of slot {s}"), "it does not decode".into());
        if let Some(b) = self.fresh.get(&s) {
            return ChunkBlob::decode(b, self.layout).ok_or_else(corrupt);
        }
        let r = self.slot_meta(s)?.blob;
        if r.is_none() {
            return Ok(ChunkBlob { terms: Vec::new(), text: ChunkText::Here(String::new()) });
        }
        ChunkBlob::decode(&self.store.read_blob(r)?, self.layout).ok_or_else(corrupt)
    }

    /// The text of a live chunk of the documents' space, which holds its texts itself. (For an
    /// index over a table see `State::texts`.)
    pub fn text(&self, s: u32) -> Result<String> {
        match self.chunk_blob(s)?.text {
            ChunkText::Here(text) => Ok(text),
            ChunkText::At(..) => Err(Error::Corrupt(format!("chunk blob of slot {s}"), "it refers to a row, and its space has none".into())),
        }
    }

    /// The term's id, creating the term.
    fn term_id(&mut self, term: &str) -> Result<u32> {
        let before = self.terms.len();
        let t = self.terms.intern(term.as_bytes())?;
        if t as usize == before {
            self.term_rows.push_empty()?;
        }
        Ok(t)
    }

    /// Apply the postings and tombstones the commit's operations left pending: sorted by
    /// term (the order within a term kept), so each term takes its changes together, however
    /// many chunks of the commit hold it. A term whose postings are in its row (most terms)
    /// is changed there, in the row's page; only the others are opened.
    pub fn settle(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            // chunks without a term
            self.pending_chunks.clear();
            return Ok(());
        }
        let _p = span(P::Postings);
        let mut pending = std::mem::take(&mut self.pending);
        let mut chunks = std::mem::take(&mut self.pending_chunks);
        sort_by_term(&mut pending, &mut self.pending_scratch);
        let store = self.store.clone();
        let mut group: Vec<Posting> = Vec::new();
        let mut scratch: Vec<Posting> = Vec::new();
        let mut i = 0;
        while i < pending.len() {
            let t = pending[i].term;
            group.clear();
            while i < pending.len() && pending[i].term == t {
                let c = chunks[pending[i].chunk as usize];
                group.push(Posting { slot: c.slot, tf: pending[i].tf, len: c.len, scope: c.scope });
                i += 1;
            }
            if !self.open.contains_key(&t) && lexical::row_is_inline(&self.term_rows.row(t as usize)?) {
                let asked = self.warm.get_mut().unwrap().take(t).is_some();
                if let Some(mut grown) = self.term_rows.update(t as usize, |row| lexical::apply_inline(row, &group, &mut scratch))? {
                    if asked {
                        grown.set_hot();
                    }
                    self.open.insert(t, Box::new(grown));
                }
                continue;
            }
            self.open_term(t)?.apply(&store, &group)?;
        }
        // the buffers serve the rest of the commit (a very large one settles several times)
        // unless this part of it was unusually large; `settled` lets go of them at its end
        pending.clear();
        chunks.clear();
        self.pending_chunks = chunks;
        if pending.capacity() <= 1 << 21 {
            self.pending = pending;
        } else {
            self.pending_scratch = Vec::new();
        }
        Ok(())
    }

    /// The end of a commit: what is pending is applied, and the buffers it was gathered and
    /// sorted in are given back unless they are small (`SETTLE_KEEP`).
    pub fn settled(&mut self) -> Result<()> {
        self.settle()?;
        if self.pending.capacity() > SETTLE_KEEP {
            self.pending = Vec::new();
        }
        if self.pending_scratch.capacity() > SETTLE_KEEP {
            self.pending_scratch = Vec::new();
        }
        if self.pending_chunks.capacity() > SETTLE_KEEP / 16 {
            self.pending_chunks = Vec::new();
        }
        if self.chunk_terms.capacity() > SETTLE_KEEP {
            self.chunk_terms = Vec::new();
        }
        if self.blob_ids.capacity() > SETTLE_KEEP {
            self.blob_ids = Vec::new();
        }
        Ok(())
    }

    /// The chunk in `slot` joins those whose changes are pending, with room for `terms` of
    /// them, and its place among them is returned: `len` 0 for a chunk that is being
    /// removed. A batch holds 65,536 chunks (an entry has 16 bits for the place): what is
    /// pending is applied first when this one would be one more.
    fn pending_chunk(&mut self, slot: u32, len: u16, scope: u32, terms: usize) -> Result<u16> {
        if self.pending_chunks.len() > u16::MAX as usize {
            self.settle()?;
        }
        let need = self.pending.len() + terms;
        if need > self.pending.capacity() {
            // twice the room each time, and not far beyond what is applied at once
            let room = (self.pending.capacity() * 2).min(SETTLE_AT + SETTLE_AT / 16).max(need);
            self.pending.reserve_exact(room - self.pending.len());
        }
        self.pending_chunks.push(PendingChunk { slot, scope, len });
        Ok((self.pending_chunks.len() - 1) as u16)
    }

    /// The term for a change: built from its row if it is not open yet. What queries held
    /// of it at rest goes with it, so the queries after the change do not decode it again.
    fn open_term(&mut self, t: u32) -> Result<&mut Postings> {
        if !self.open.contains_key(&t) {
            let mut p = Postings::from_row(&self.store, &self.term_rows.row(t as usize)?)?;
            if let Some(l) = self.warm.get_mut().unwrap().take(t) {
                p.adopt(&l, self.keep);
            }
            self.open.insert(t, Box::new(p));
        }
        Ok(&mut **self.open.get_mut(&t).unwrap())
    }

    /// A term's runs for reading, without warming it.
    fn load_term(&self, t: u32) -> Result<Loaded> {
        debug_assert!(self.pending.is_empty(), "a read before the commit's postings are settled");
        match self.open.get(&t) {
            Some(p) => p.load(&self.store, !self.keep, false),
            None => Postings::load_row(&self.store, &self.term_rows.row(t as usize)?, !self.keep),
        }
    }

    // ---- applying committed operations ----

    /// `number`: that of the vector of the row, where the space refers to its table's.
    fn apply_numbered(&mut self, op: &Op, number: u32) -> Result<()> {
        // a very large commit settles as it goes, a million postings at a time
        if self.pending.len() >= SETTLE_AT {
            self.settle()?;
        }
        match op {
            Op::Put(d) => self.put(d, number)?,
            Op::Delete(doc_id) => {
                self.drop_doc(doc_id)?;
                self.set_acl(doc_id, BTreeSet::new())?;
            }
            Op::Grant(doc_id, g) => {
                let mut groups: BTreeSet<String> = self.acl_groups(doc_id)?.into_iter().collect();
                groups.insert(g.clone());
                self.set_acl(doc_id, groups)?;
            }
            Op::Revoke(doc_id, g) => {
                let mut groups: BTreeSet<String> = self.acl_groups(doc_id)?.into_iter().collect();
                groups.remove(g);
                self.set_acl(doc_id, groups)?;
            }
            Op::Members(..) => return Err(Error::Invalid("memberships belong to the database, not to one space".into())),
            Op::Vectors(items) => self.set_vectors(items)?,
            Op::Failed(items, error) => self.mark_failed(items, error)?,
            Op::Retry => {
                self.failed.clear();
                self.last_error = None;
            }
            Op::Meta { doc_id, acl, attrs } => {
                self.set_acl(doc_id, acl.iter().cloned().collect())?;
                for s in self.doc_slots(doc_id)? {
                    for (col, v) in self.columns.iter_mut().zip(attrs) {
                        match (col, v) {
                            (Column::Int(a), AttrValue::Int(x)) => a.set(s as usize, &[*x])?,
                            (Column::Text(a, dict), AttrValue::Text(x)) => {
                                let id = dict.id(x);
                                a.set(s as usize, &[id])?;
                            }
                            _ => return Err(Error::Corrupt("log".into(), "an attribute of the wrong type".into())),
                        }
                    }
                }
            }
            Op::Profile(json) => {
                self.profile = match json {
                    Some(j) => Some((j.clone(), FusionProfile::parse(j)?)),
                    None => None,
                };
            }
        }
        Ok(())
    }

    fn put(&mut self, d: &PreparedDoc, number: u32) -> Result<()> {
        {
            let _p = span(P::DropDoc);
            self.drop_doc(&d.doc_id)?;
        }
        // the ACL first, so each new slot joins its groups' bitmaps as it is added
        let idx = {
            let _p = span(P::DocMeta);
            self.set_acl(&d.doc_id, d.acl.iter().cloned().collect())?;
            self.docs.intern(&d.doc_id)?
        };
        let mut slots = Vec::with_capacity(d.chunks.len());
        for c in &d.chunks {
            slots.push(self.add_slot(d, idx, c, number)?);
        }
        if !slots.is_empty() {
            self.live_docs += 1;
        }
        self.docs.set_slots(idx, slots)
    }

    fn drop_doc(&mut self, doc_id: &str) -> Result<()> {
        if let Some(idx) = self.docs.id_of(doc_id)? {
            let old = self.docs.slots(idx)?;
            if !old.is_empty() {
                self.live_docs -= 1;
                for s in old {
                    self.kill_slot(s)?;
                }
                self.docs.set_slots(idx, Vec::new())?;
            }
        }
        Ok(())
    }

    fn add_slot(&mut self, d: &PreparedDoc, doc_idx: u32, c: &PreparedChunk, number: u32) -> Result<u32> {
        let columns = span(P::SlotColumns);
        let len = c.len.min(MAX_LEN);
        // a chunk without a vector (it comes later, or the space has none) holds zeros
        let zeros;
        let vector: &[f32] = if c.vector.is_empty() {
            zeros = vec![0f32; self.width()];
            &zeros
        } else {
            &c.vector
        };
        let s = match self.free.pop() {
            Some(s) => {
                self.vectors.put(s as usize, vector, number)?;
                s
            }
            None => {
                let s = self.alive.len() as u32;
                self.alive.push(false);
                self.slots.push(&[0u32; SLOT_ROW])?;
                self.slot_tenant.push(&[0])?;
                for col in &mut self.columns {
                    match col {
                        Column::Int(a) => a.push(&[0])?,
                        Column::Text(a, _) => a.push(&[0])?,
                    }
                }
                self.vectors.put(s as usize, vector, number)?;
                self.q8.push_slot()?;
                s
            }
        };
        let i = s as usize;
        self.alive.set(i);
        let tenant = self.tenant_id(&d.tenant);
        let scope = self.tenant_scope[tenant as usize];
        self.slot_tenant.set(i, &[tenant])?;
        for (col, v) in self.columns.iter_mut().zip(&d.attrs) {
            match (col, v) {
                (Column::Int(a), AttrValue::Int(x)) => a.set(i, &[*x])?,
                (Column::Text(a, dict), AttrValue::Text(x)) => {
                    let id = dict.id(x);
                    a.set(i, &[id])?;
                }
                _ => unreachable!("attributes are type-checked before they are staged"),
            }
        }
        self.q8.set(i, vector)?;
        let empty = c.terms.is_empty() && !c.text.trim().is_empty();
        {
            let row = self.slots.row_mut(i)?;
            row[0] = doc_idx;
            row[1] = d.version as u64 as u32;
            row[2] = ((d.version as u64) >> 32) as u32;
            row[3] = c.ordinal;
            row[4] = len;
            row[5] = empty as u32;
            BlobRef::NONE.to_words(&mut row[6..10]);
        }
        self.empty_token_chunks += empty as usize;
        self.live_chunks += 1;
        for gid in self.acl_of(doc_idx)? {
            self.group_slots[gid as usize].insert(s);
            self.group_dirty[gid as usize] = true;
        }

        drop(columns);
        let mut terms = std::mem::take(&mut self.chunk_terms);
        terms.clear();
        terms.reserve(c.terms.len());
        {
            let _p = span(P::TermIds);
            let chunk = self.pending_chunk(s, len as u16, scope, c.terms.len())?;
            for (term, tf) in c.terms.iter() {
                let t = self.term_id(term)?;
                let tf = tf.min(MAX_TF);
                self.pending.push(Pending { term: t, tf: tf as u16, chunk });
                terms.push((t, tf));
            }
        }
        let st = &mut self.stats[scope as usize];
        st.n += 1;
        st.total_len += len as u64;
        {
            // as the checkpoint will write it, which is a fifth of the list of its terms
            let _p = span(P::FreshChunk);
            let blob = ChunkBlob::encode_parts(&terms, &c.text, c.at, self.layout, &mut self.blob_ids)?;
            self.fresh.insert(s, blob.into_boxed_slice());
        }
        self.chunk_terms = terms;
        if c.vector.is_empty() {
            // in a space with vectors, this chunk waits for its own
            if self.schema.dim > 0 {
                self.novec.insert(s);
            }
        } else {
            let _p = span(P::AnnInsert);
            self.ann.insert(s, c.part, &c.vector);
        }
        Ok(s)
    }

    fn kill_slot(&mut self, s: u32) -> Result<()> {
        let i = s as usize;
        let blob = self.chunk_blob(s)?;
        self.fresh.remove(&s);
        let meta = self.slot_meta(s)?;
        if !meta.blob.is_none() {
            self.released.push(meta.blob);
            BlobRef::NONE.to_words(&mut self.slots.row_mut(i)?[6..10]);
        }
        let scope = self.tenant_scope[self.tenant_of(s)? as usize];
        {
            let st = &mut self.stats[scope as usize];
            st.n -= 1;
            st.total_len -= meta.len as u64;
        }
        // a tombstone for each of the chunk's postings
        let chunk = self.pending_chunk(s, 0, scope, blob.terms.len())?;
        self.pending.extend(blob.terms.iter().map(|&(t, _)| Pending { term: t, tf: 0, chunk }));
        for gid in self.acl_of(meta.doc)? {
            self.group_slots[gid as usize].remove(s);
            self.group_dirty[gid as usize] = true;
        }
        if !self.novec.remove(s) {
            self.ann.remove(s);
        }
        self.failed.remove(s);
        self.empty_token_chunks -= meta.text_empty as usize;
        self.live_chunks -= 1;
        self.alive.clear(i);
        self.free_pending.push(s);
        Ok(())
    }

    pub fn set_acl(&mut self, doc_id: &str, groups: BTreeSet<String>) -> Result<()> {
        let idx = self.docs.intern(doc_id)?;
        let old = self.acl_of(idx)?;
        let mut new: Vec<u32> = groups.iter().map(|g| self.group_id(g)).collect();
        new.sort_unstable();
        new.dedup();
        let slots = self.docs.slots(idx)?;
        for &gid in old.iter().filter(|g| !new.contains(g)) {
            for &s in &slots {
                self.group_slots[gid as usize].remove(s);
            }
            self.group_dirty[gid as usize] = true;
        }
        for &gid in new.iter().filter(|g| !old.contains(g)) {
            for &s in &slots {
                self.group_slots[gid as usize].insert(s);
            }
            self.group_dirty[gid as usize] = true;
        }
        let set = if new.is_empty() { NONE_SET } else { self.acl_set_id(new) };
        self.docs.set_acl(idx, set)
    }

    /// The groups of a document's ACL, by name.
    fn acl_groups(&self, doc_id: &str) -> Result<Vec<String>> {
        match self.docs.id_of(doc_id)? {
            Some(idx) => Ok(self.acl_of(idx)?.iter().map(|&g| self.group_names[g as usize].clone()).collect()),
            None => Ok(Vec::new()),
        }
    }

    // ---- the approximate index ----

    /// Choose each new chunk's partition before the commit is written, deterministically from
    /// the state the commit applies to (so a replay of the log makes the same choice).
    pub fn plan_partitions(&self, mut chunks: Vec<&mut PreparedChunk>) {
        chunks.retain(|c| !c.vector.is_empty());
        if self.ann.partitions() == 0 || chunks.is_empty() {
            return;
        }
        let work = chunks.len() * self.ann.partitions() * self.schema.dim;
        let threads = if work < PARALLEL_WORK { 1 } else { available_threads().min(chunks.len().div_ceil(64)).max(1) };
        let per = chunks.len().div_ceil(threads).max(1);
        let ann = &self.ann;
        std::thread::scope(|sc| {
            for part in chunks.chunks_mut(per) {
                sc.spawn(move || {
                    for c in part.iter_mut() {
                        c.part = ann.nearest(&c.vector).unwrap_or(NONE);
                    }
                });
            }
        });
    }

    pub fn maintain_ann(&mut self, budget: usize) -> Result<usize> {
        let (docs, slots) = (&self.docs, &self.slots);
        let id = move |s: u32| chunk_id_of(docs, slots, s);
        self.ann.maintain(&self.vectors.reader(), &id, budget)
    }

    pub fn check_ann(&self) -> std::result::Result<(), String> {
        if let Some(s) = self.novec.iter().find(|&s| !self.alive.get(s as usize)) {
            return Err(format!("slot {s} waits for a vector but is not live"));
        }
        if !self.failed.is_subset(&self.novec) {
            return Err("a chunk with a vector is marked as failed".into());
        }
        if self.schema.dim == 0 {
            // a space without vectors: nothing is in the approximate index
            return self.ann.check(&Bitmap::new(self.alive.len()));
        }
        self.ann.check(&self.with_vectors(&self.alive))
    }

    /// The cost model's view of an approximate request (see `Ivf::plan`).
    pub fn ann_plan(&self, q: &[f32], k: usize, reads: usize, eligible: &Bitmap, n_eligible: usize) -> Result<ScanPlan> {
        let selectivity = n_eligible as f64 / self.live_chunks.max(1) as f64;
        self.ann.plan(q, k, reads, selectivity, eligible, n_eligible, self.scan_threads(n_eligible), load_rate(&self.exact_rerank_rate))
    }

    pub fn ann_reprice(&self, sp: &mut ScanPlan, k: usize, reads: usize, eligible: &Bitmap) -> Result<()> {
        self.ann.reprice(sp, k, reads, eligible)
    }

    pub fn dense_approx(&self, q: &[f32], k: usize, patience: usize, beta: f64, sp: &ScanPlan, eligible: &Bitmap) -> Result<AnnResult> {
        let id = |s: u32| self.chunk_id(s);
        let vectors = self.vectors.reader();
        let data = Data { vectors: &vectors, q8: &self.q8, id: &id };
        self.ann.search(q, k, patience, beta, sp, &data, eligible)
    }

    /// For the background calibration: the recall an approximate search of `q` would reach at
    /// every stopping scale (see `calibration::curve`), from the exact answer and the scan's
    /// full trajectory. `patience` and `beta` are the rule's unscaled values for this search.
    /// None if fewer than one eligible chunk.
    pub fn recall_curve(&self, q: &[f32], k: usize, eligible: &Bitmap, patience: usize, beta: f64) -> Result<Option<calibration::Curve>> {
        let slots: Vec<u32> = eligible.ones().collect();
        let exact = self.dense_topk(q, k, &slots)?;
        let expected = exact.len().min(k);
        if expected == 0 {
            return Ok(None);
        }
        let kth = exact[expected - 1].1;
        let id = |s: u32| self.chunk_id(s);
        let vectors = self.vectors.reader();
        let data = Data { vectors: &vectors, q8: &self.q8, id: &id };
        let steps = self.ann.trajectory(q, k, kth, &data, eligible)?;
        Ok(Some(calibration::curve(&steps, k, expected, crate::ann::MIN_PROBE, patience, beta)))
    }

    /// Mean quantization error of the int8 copy over the live chunks, for status.
    pub fn int8_mean_err(&self) -> f64 {
        self.q8.mean_err(self.alive.ones())
    }

    // ---- reads ----

    pub fn visible(&self, principal: &str, doc_id: &str) -> Result<bool> {
        let Some(mine) = self.members.get(principal) else { return Ok(false) };
        Ok(self.acl_groups(doc_id)?.iter().any(|g| mine.contains(g)))
    }

    /// Slots ever used (live or not): the length of an eligibility bitmap.
    pub fn slot_count(&self) -> usize {
        self.alive.len()
    }

    /// The slots of a document's chunks; none if there is no such document.
    pub fn doc_slots(&self, doc_id: &str) -> Result<Vec<u32>> {
        match self.docs.id_of(doc_id)? {
            Some(idx) => self.docs.slots(idx),
            None => Ok(Vec::new()),
        }
    }

    /// The slots of the chunks of the named documents (names without a document are skipped).
    /// A few documents are looked up one by one; for many, the documents are marked and the
    /// slot rows read once in order, which costs the same whatever the number of documents.
    pub fn slots_of_docs(&self, names: &[String]) -> Result<Bitmap> {
        let n = self.alive.len();
        let mut out = Bitmap::new(n);
        if names.len().saturating_mul(16) < n {
            for name in names {
                for s in self.doc_slots(name)? {
                    out.set(s as usize);
                }
            }
            return Ok(out);
        }
        let known = self.docs.len();
        let mut marked = Bitmap::new(known);
        for name in names {
            if let Some(idx) = self.docs.id_of(name)? {
                marked.set(idx as usize);
            }
        }
        let per = self.slots.rows_per_page();
        for p in 0..self.slots.pages() {
            let page = self.slots.page_seq(p)?;
            for (i, row) in page.chunks_exact(SLOT_ROW).enumerate() {
                let s = p * per + i;
                if s < n && self.alive.get(s) && (row[0] as usize) < known && marked.get(row[0] as usize) {
                    out.set(s);
                }
            }
        }
        Ok(out)
    }

    /// `eligible_bitmap` further restricted to the slots in `extra` (a join's verdict).
    pub fn eligible_with(&self, principal: Option<&str>, filter: Option<&Filter>, extra: Option<&Bitmap>) -> Result<Bitmap> {
        let mut e = self.eligible_bitmap(principal, filter)?;
        if let Some(x) = extra {
            e.and(x);
        }
        Ok(e)
    }

    /// Live chunk slots the principal may see that pass the filter.
    pub fn eligible_bitmap(&self, principal: Option<&str>, filter: Option<&Filter>) -> Result<Bitmap> {
        let mut e = self.alive.clone();
        if let Some(p) = principal {
            let mut allowed = Bitmap::new(self.alive.len());
            for g in self.members.get(p).into_iter().flatten() {
                if let Some(&gid) = self.group_ids.get(g) {
                    for s in &self.group_slots[gid as usize] {
                        allowed.set(s as usize);
                    }
                }
            }
            e.and(&allowed);
        }
        if let Some(f) = filter {
            e.and(&f.bitmap(self)?);
        }
        Ok(e)
    }

    pub fn slot_of(&self, chunk_id: &str) -> Result<Option<u32>> {
        // chunk ids are "<doc_id>#<version>#<ordinal>" and doc ids may contain '#'
        let mut parts = chunk_id.rsplitn(3, '#');
        let (Some(ordinal), Some(version), Some(doc_id)) = (parts.next(), parts.next(), parts.next()) else { return Ok(None) };
        let (Ok(ordinal), Ok(version)) = (ordinal.parse::<u32>(), version.parse::<i64>()) else { return Ok(None) };
        self.find(doc_id, version, ordinal)
    }

    /// The slot of the live chunk (document, version, ordinal).
    pub fn find(&self, doc_id: &str, version: i64, ordinal: u32) -> Result<Option<u32>> {
        let Some(idx) = self.docs.id_of(doc_id)? else { return Ok(None) };
        for s in self.docs.slots(idx)? {
            let m = self.slot_meta(s)?;
            if m.version == version && m.ordinal == ordinal {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// The id of the live chunk of a document with this ordinal.
    pub fn chunk_of(&self, doc_id: &str, ordinal: u32) -> Result<Option<String>> {
        for s in self.doc_slots(doc_id)? {
            if self.slot_meta(s)?.ordinal == ordinal {
                return Ok(Some(self.chunk_id(s)));
            }
        }
        Ok(None)
    }

    pub fn slot_doc(&self, s: u32) -> Result<String> {
        self.docs.name(self.slot_meta(s)?.doc)
    }

    pub fn slot_attrs(&self, s: u32) -> Result<(Vec<AttrValue>, String)> {
        let i = s as usize;
        let mut attrs = Vec::with_capacity(self.columns.len());
        for c in &self.columns {
            attrs.push(match c {
                Column::Int(a) => AttrValue::Int(a.row(i)?[0]),
                Column::Text(a, dict) => AttrValue::Text(dict.values.get(a.row(i)?[0] as usize).cloned().unwrap_or_default()),
            });
        }
        let tenant = self.tenants.values.get(self.tenant_of(s)? as usize).cloned().unwrap_or_default();
        Ok((attrs, tenant))
    }

    pub fn hit(&self, s: u32, score: f64) -> Result<Hit> {
        let m = self.slot_meta(s)?;
        let doc_id = self.docs.name(m.doc)?;
        Ok(Hit { chunk_id: crate::model::chunk_id(&doc_id, m.version, m.ordinal), doc_id, version: m.version, score, details: None, pending: self.novec.contains(s) })
    }

    pub fn chunk_id(&self, s: u32) -> String {
        chunk_id_of(&self.docs, &self.slots, s)
    }

    /// Cosine between `q` and the vector of `s` (0 if either is zero).
    pub fn cosine(&self, q: &[f32], s: u32) -> Result<f64> {
        let vectors = self.vectors.reader();
        let v = vectors.row(s as usize)?;
        let (mut dot, mut qq, mut vv) = (0.0f64, 0.0f64, 0.0f64);
        for (a, b) in q.iter().zip(v.iter()) {
            dot += *a as f64 * *b as f64;
            qq += *a as f64 * *a as f64;
            vv += *b as f64 * *b as f64;
        }
        Ok(if qq > 0.0 && vv > 0.0 { dot / (qq.sqrt() * vv.sqrt()) } else { 0.0 })
    }

    fn by_score_then_id(&self, a: (u32, f64), b: (u32, f64), ascending: bool) -> Ordering {
        let ord = if ascending { a.1.total_cmp(&b.1) } else { b.1.total_cmp(&a.1) };
        ord.then_with(|| if a.0 == b.0 { Ordering::Equal } else { self.chunk_id(a.0).cmp(&self.chunk_id(b.0)) })
    }

    fn distances(&self, q: &[f32], eligible: &[u32]) -> Result<Vec<(u32, f64)>> {
        let mut out = Vec::with_capacity(eligible.len());
        let vectors = self.vectors.reader();
        for &s in eligible {
            let v = vectors.row(s as usize)?;
            out.push((s, l2(q, &v) as f64));
        }
        Ok(out)
    }

    /// Every eligible chunk by exact L2 distance; ties break on chunk id.
    pub fn dense_ranked(&self, q: &[f32], eligible: &[u32]) -> Result<Vec<(u32, f64)>> {
        let mut scored = self.distances(q, eligible)?;
        scored.sort_unstable_by(|a, b| self.by_score_then_id(*a, *b, true));
        Ok(scored)
    }

    /// Threads an exact scan of `n` chunks uses.
    pub fn scan_threads(&self, n: usize) -> usize {
        if n * self.schema.dim < PARALLEL_WORK {
            1
        } else {
            available_threads().min(n / 1024).max(1)
        }
    }

    /// The exact top k of `dense_ranked`, without sorting everything.
    pub fn dense_topk(&self, q: &[f32], k: usize, eligible: &[u32]) -> Result<Vec<(u32, f64)>> {
        Ok(self.dense_topk_traced(q, k, eligible)?.0)
    }

    /// `dense_topk` plus (chunks whose int8 bound was evaluated, chunks whose f32 vector was
    /// read). The int8 copy is scanned first: the k smallest upper bounds give a threshold, and
    /// only chunks whose lower bound is at or below it are re-ranked in f32 (see `int8`). Every
    /// chunk that could be in the top k is among them, so the answer is identical to the f32
    /// scan. Large scans are split across threads; (distance, chunk id) is a total order, so
    /// the answer does not depend on the split.
    pub fn dense_topk_traced(&self, q: &[f32], k: usize, eligible: &[u32]) -> Result<(Vec<(u32, f64)>, usize, usize)> {
        let n = eligible.len();
        if k == 0 || n == 0 {
            return Ok((Vec::new(), 0, 0));
        }
        if k >= n {
            return Ok((self.topk_f32(q, k, eligible)?, 0, n));
        }
        let qc = self.q8.query(q);
        let qc = &qc;
        let threads = self.scan_threads(n);
        let parts: Vec<(Vec<(f64, u32)>, Vec<(f64, u32)>)> = if threads <= 1 {
            vec![self.q8.scan(qc, eligible, k)?]
        } else {
            let per = n.div_ceil(threads);
            std::thread::scope(|sc| {
                let handles: Vec<_> = eligible.chunks(per).map(|part| sc.spawn(move || self.q8.scan(qc, part, k))).collect();
                handles.into_iter().map(|h| h.join().expect("scan thread panicked")).collect::<Result<Vec<_>>>()
            })?
        };
        // each part holds min(k, its size) upper bounds, so there are at least k in total
        let mut ubs: Vec<f64> = parts.iter().flat_map(|p| p.0.iter().map(|x| x.0)).collect();
        ubs.sort_by(f64::total_cmp);
        let tau = ubs[k - 1];
        let cands: Vec<u32> = parts.iter().flat_map(|p| p.1.iter().filter(|c| c.0 <= tau).map(|c| c.1)).collect();
        update_rate(&self.exact_rerank_rate, cands.len() as f64 / n as f64);
        Ok((self.topk_f32(q, k, &cands)?, n, cands.len()))
    }

    /// The exact top k by f32 distances alone, split across threads when large.
    fn topk_f32(&self, q: &[f32], k: usize, eligible: &[u32]) -> Result<Vec<(u32, f64)>> {
        let threads = self.scan_threads(eligible.len());
        if threads <= 1 {
            return self.topk_serial(q, k, eligible);
        }
        let per = eligible.len().div_ceil(threads);
        let parts: Vec<Vec<(u32, f64)>> = std::thread::scope(|sc| {
            let handles: Vec<_> = eligible.chunks(per).map(|part| sc.spawn(move || self.topk_serial(q, k, part))).collect();
            handles.into_iter().map(|h| h.join().expect("scan thread panicked")).collect::<Result<Vec<_>>>()
        })?;
        let mut all: Vec<(u32, f64)> = parts.into_iter().flatten().collect();
        all.sort_unstable_by(|a, b| self.by_score_then_id(*a, *b, true));
        all.truncate(k);
        Ok(all)
    }

    fn topk_serial(&self, q: &[f32], k: usize, eligible: &[u32]) -> Result<Vec<(u32, f64)>> {
        let mut scored = self.distances(q, eligible)?;
        if k < scored.len() {
            scored.select_nth_unstable_by(k, |a, b| self.by_score_then_id(*a, *b, true));
            scored.truncate(k);
        }
        scored.sort_unstable_by(|a, b| self.by_score_then_id(*a, *b, true));
        Ok(scored)
    }

    /// The query terms that exist in the index, with their runs, in query order (the
    /// summation order, which fixes every bit of a score). `terms` must be sorted and unique.
    /// Without a budget a term's runs stay decoded after the first query, whether or not the
    /// term changes (E12: a changed term shares its runs with the queries; before, each query
    /// decoded and copied them).
    fn query_terms(&self, terms: &[String]) -> Result<Vec<(u32, Arc<Loaded>)>> {
        let mut out = Vec::with_capacity(terms.len());
        for t in terms {
            let Some(id) = self.terms.get(t.as_bytes())? else { continue };
            if let Some(p) = self.open.get(&id) {
                out.push((id, Arc::new(p.load(&self.store, !self.keep, true)?)));
                continue;
            }
            if let Some(l) = self.warm.lock().unwrap().map.get(&id) {
                out.push((id, l.clone()));
                continue;
            }
            let l = Arc::new(Postings::load_row(&self.store, &self.term_rows.row(id as usize)?, !self.keep)?);
            self.warm.lock().unwrap().insert(id, &l, self.warm_cap);
            out.push((id, l));
        }
        Ok(out)
    }

    fn with_index<T>(&self, f: impl FnOnce(&Index<'_>) -> T) -> T {
        let id = |s: u32| self.chunk_id(s);
        let ix = Index { store: &self.store, stats: &self.stats, id: &id };
        f(&ix)
    }

    /// Every allowed chunk holding a query term, by BM25 with its own scope's statistics;
    /// ties break on chunk id.
    #[cfg(test)]
    pub fn lexical_ranked(&self, terms: &[String], allowed: &Bitmap) -> Result<Vec<(u32, f64)>> {
        let n = allowed.count();
        let qt = self.query_terms(terms)?;
        Ok(self.with_index(|ix| lexical::topk(ix, &qt, allowed, n, n))?.0)
    }

    /// The first k of `lexical_ranked`, found with early termination (see `lexical`), and how
    /// the search went.
    pub fn lexical_topk(&self, terms: &[String], allowed: &Bitmap, n_allowed: usize, k: usize) -> Result<(Vec<(u32, f64)>, LexStats)> {
        let qt = {
            let _p = span(P::QueryTerms);
            self.query_terms(terms)?
        };
        let _p = span(P::LexSearch);
        self.with_index(|ix| lexical::topk(ix, &qt, allowed, n_allowed, k))
    }

    /// The rank (1-based) and score of `slot` in `lexical_ranked`, without ranking everything;
    /// None if it holds no query term.
    pub fn lexical_rank(&self, terms: &[String], allowed: &Bitmap, slot: u32) -> Result<Option<(usize, f64)>> {
        let qt = self.query_terms(terms)?;
        self.with_index(|ix| lexical::rank_of(ix, &qt, allowed, allowed.count(), slot))
    }

    fn row(&self, s: u32) -> Result<(String, String, i64)> {
        let m = self.slot_meta(s)?;
        let doc = self.docs.name(m.doc)?;
        Ok((crate::model::chunk_id(&doc, m.version, m.ordinal), doc, m.version))
    }

    /// Live chunks whose every term has its posting: what the lexical channel can return.
    /// Reads the whole index once (every term's runs) rather than each chunk's terms.
    pub fn lexical_indexed(&self) -> Result<Vec<(String, String, i64)>> {
        let n = self.alive.len();
        let mut hits = vec![0u32; n];
        for t in 0..self.term_rows.rows() {
            self.load_term(t as u32)?.walk(&self.store, |p| {
                if (p.slot as usize) < n {
                    hits[p.slot as usize] += 1;
                }
            })?;
        }
        let mut out = Vec::new();
        for s in self.alive.ones() {
            let blob = self.chunk_blob(s)?;
            if hits[s as usize] as usize == blob.terms.len() {
                out.push(self.row(s)?);
            }
        }
        Ok(out)
    }

    /// Whether the postings agree with the chunks: each term holds as many postings as it
    /// counts (in all, and by scope), none of them for a slot without a chunk, and every live
    /// chunk has one posting for each of its terms. Reads the whole index.
    pub fn check_lexical(&self) -> std::result::Result<(), String> {
        let n = self.alive.len();
        let mut hits = vec![0u32; n];
        for t in 0..self.term_rows.rows() {
            let l = self.load_term(t as u32).map_err(|e| format!("term {t}: {e}"))?;
            let mut live = 0usize;
            let mut stray = None;
            l.walk(&self.store, |p| {
                live += 1;
                if p.slot as usize >= n || !self.alive.get(p.slot as usize) {
                    stray = Some(p.slot);
                } else {
                    hits[p.slot as usize] += 1;
                }
            })
            .map_err(|e| format!("term {t}: {e}"))?;
            if let Some(slot) = stray {
                return Err(format!("term {t} has a posting for slot {slot}, which holds no chunk"));
            }
            let df: u32 = l.df.iter().map(|d| d.1).sum();
            if live != l.len() || df as usize != live {
                return Err(format!("term {t} holds {live} postings, counts {} and has a document frequency of {df}", l.len()));
            }
        }
        for s in self.alive.ones() {
            let terms = self.chunk_blob(s).map_err(|e| format!("slot {s}: {e}"))?.terms.len();
            if hits[s as usize] as usize != terms {
                return Err(format!("the chunk in slot {s} has {terms} terms and {} postings", hits[s as usize]));
            }
        }
        Ok(())
    }

    /// Every live chunk: the base records.
    pub fn base_rows(&self) -> Result<Vec<(String, String, i64)>> {
        self.alive.ones().map(|s| self.row(s)).collect()
    }

    /// Live chunks that are members of the approximate index: what the dense channel's
    /// approximate search can return.
    pub fn dense_indexed(&self) -> Result<Vec<(String, String, i64)>> {
        self.alive.ones().filter(|&s| self.ann.part_of(s) != NONE).map(|s| self.row(s)).collect()
    }

    // ---- chunks without a vector ----

    /// Live chunks without a vector, and those among them whose embedding failed.
    pub fn unembedded(&self) -> (u64, u64) {
        (self.novec.len(), self.failed.len())
    }

    pub fn has_vector(&self, s: u32) -> bool {
        !self.novec.contains(s)
    }

    /// What the dense channel can rank: `eligible` without the chunks that have no vector.
    pub fn with_vectors(&self, eligible: &Bitmap) -> Bitmap {
        let mut e = eligible.clone();
        for s in &self.novec {
            if (s as usize) < e.len() {
                e.clear(s as usize);
            }
        }
        e
    }

    /// Up to `n` chunks waiting for their embedding (the failed ones do not wait), in slot
    /// order: (document, version, ordinal, slot).
    fn waiting(&self, n: usize) -> Result<Vec<(String, i64, u32, u32)>> {
        let mut out = Vec::new();
        for s in &self.novec {
            if out.len() >= n {
                break;
            }
            if self.failed.contains(s) {
                continue;
            }
            let m = self.slot_meta(s)?;
            out.push((self.docs.name(m.doc)?, m.version, m.ordinal, s));
        }
        Ok(out)
    }

    /// Every live chunk with the state of its embedding: "current", "pending" or "failed".
    pub fn embedding_states(&self) -> Result<Vec<(String, &'static str)>> {
        let mut out = Vec::with_capacity(self.live_chunks);
        for s in self.alive.ones() {
            let state = if self.failed.contains(s) {
                "failed"
            } else if self.novec.contains(s) {
                "pending"
            } else {
                "current"
            };
            out.push((self.chunk_id(s), state));
        }
        Ok(out)
    }

    fn set_vectors(&mut self, items: &[(String, i64, u32, Vec<f32>)]) -> Result<()> {
        for (doc, version, ordinal, v) in items {
            let Some(s) = self.find(doc, *version, *ordinal)? else { continue };
            if !self.novec.contains(s) {
                continue;
            }
            if v.len() != self.schema.dim || self.schema.dim == 0 {
                return Err(Error::Corrupt("log".into(), format!("a vector of {} dimensions for a space of {}", v.len(), self.schema.dim)));
            }
            if self.vectors.are_of_rows() {
                return Err(Error::Corrupt("log".into(), "a vector by itself for a space that has those of its table".into()));
            }
            self.vectors.put(s as usize, v, NONE)?;
            self.q8.set(s as usize, v)?;
            self.ann.insert(s, NONE, v);
            self.novec.remove(s);
            self.failed.remove(s);
        }
        if !items.is_empty() && self.failed.is_empty() {
            self.last_error = None;
        }
        Ok(())
    }

    fn mark_failed(&mut self, items: &[(String, i64, u32)], error: &str) -> Result<()> {
        for (doc, version, ordinal) in items {
            if let Some(s) = self.find(doc, *version, *ordinal)? {
                if self.novec.contains(s) {
                    self.failed.insert(s);
                }
            }
        }
        self.last_error = Some(error.to_string());
        Ok(())
    }

    pub fn acl_pairs(&self) -> Result<Vec<(String, String)>> {
        let mut out: Vec<(String, String)> = Vec::new();
        for idx in 0..self.docs.len() as u32 {
            let groups = self.acl_of(idx)?;
            if groups.is_empty() {
                continue;
            }
            let name = self.docs.name(idx)?;
            for g in groups {
                out.push((name.clone(), self.group_names[g as usize].clone()));
            }
        }
        out.sort();
        Ok(out)
    }
}

/// The texts of the chunks of a space: those of a retrieval index lie in the rows of its
/// table. The chunks of one document are best asked for one after the other: its row is read
/// once.
pub struct Texts<'a> {
    tables: &'a Tables,
    sp: &'a Space,
    def: Option<&'a RetrievalDef>,
    row: Option<(u32, String)>,
}

impl Texts<'_> {
    pub fn of(&mut self, slot: u32) -> Result<String> {
        let (from, len) = match self.sp.chunk_blob(slot)?.text {
            ChunkText::Here(text) => return Ok(text),
            ChunkText::At(from, len) => (from as usize, len as usize),
        };
        let doc = self.sp.slot_meta(slot)?.doc;
        if self.row.as_ref().is_none_or(|(d, _)| *d != doc) {
            let def = self.def.ok_or_else(|| Error::Corrupt(format!("retrieval space {}", self.sp.id), "it has no definition".into()))?;
            self.row = Some((doc, row_parts(self.tables, def, &self.sp.docs.name(doc)?, false, &HashMap::new())?.0));
        }
        let text = self.row.as_ref().map_or("", |r| &r.1);
        text.get(from..from + len).map(str::to_string).ok_or_else(|| Error::Corrupt(format!("retrieval space {}", self.sp.id), format!("the chunk in slot {slot} lies outside its row's text")))
    }
}

/// What an index reads of a committed row: the joined text of its text columns and, if it is
/// asked for, the vector of its vector column.
fn row_parts(tables: &Tables, def: &RetrievalDef, doc: &str, with_vector: bool, written: &HashMap<(u32, &[u8]), &[u8]>) -> Result<(String, Option<Vec<f32>>)> {
    let gone = || Error::Corrupt(format!("retrieval index {}", def.name), format!("the row of its document {doc} is not there"));
    let table = tables.catalog.by_id(def.table).ok_or_else(gone)?;
    let key = crate::retrieval::key_of_name(table, doc).ok_or_else(gone)?;
    let vector = match def.vectors {
        VectorSource::Column(c) if with_vector => Some(c),
        _ => None,
    };
    let mut used = vec![false; table.columns.len()];
    for &c in def.text.iter().chain(&vector) {
        *used.get_mut(c as usize).ok_or_else(gone)? = true;
    }
    let mut row = Vec::new();
    match written.get(&(table.id, &key[..])) {
        Some(r) => table.decode_used(&RowRef::of(r), &used, &mut row)?,
        None => View { base: tables, overlay: None }.with(table.id, &key, |r| table.decode_used(&r, &used, &mut row))?.ok_or_else(gone)?,
    }
    let text = crate::retrieval::row_text(def, table, &row)?;
    let vector = match vector.map(|c| row.swap_remove(c as usize)) {
        Some(Value::Vector(v)) => Some(v),
        _ => None,
    };
    Ok((text, vector))
}

/// Everything committed: the retrieval spaces (0 is the one the document API writes; each
/// retrieval index over a table has its own), the relational tables, and who belongs to
/// which groups.
pub struct State {
    pub csn: u64,
    spaces: BTreeMap<u32, Space>,
    /// Spaces of dropped retrieval indexes, released by the next checkpoint.
    dropped: Vec<Space>,
    pub tables: Tables,
    members: Arc<Members>,
    ann_seed: u64,
    store: Arc<Store>,
    keep: bool,
    /// See `set_warm_cap`.
    warm_cap: usize,
    /// How the spaces made from here on are written.
    layout: Layout,
    /// See `Head14::whole_rows`.
    whole_rows: bool,
    /// The next checkpoint brings what is laid out as before E14 to the layouts of now
    /// (`bring_up`).
    bring_up: bool,
}

fn serialized<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    postcard::to_allocvec(v).map_err(|e| Error::Storage(e.to_string()))
}

impl State {
    pub fn new(schema: Schema, ann_seed: u64, store: Arc<Store>, keep: bool, layout: Layout) -> Result<Self> {
        let mut spaces = BTreeMap::new();
        spaces.insert(0, Space::new(schema, ann_seed, store.clone(), keep, layout)?);
        let mut tables = Tables::new(store.clone(), keep);
        // a program that lays out what it makes as before E14 writes long rows as then, too
        tables.whole_rows = layout == Layout::BEFORE_E14;
        Ok(State { csn: 0, spaces, dropped: Vec::new(), tables, members: Arc::new(Members::new()), ann_seed, store, keep, warm_cap: WARM_DEFAULT, layout, whole_rows: layout == Layout::BEFORE_E14, bring_up: false })
    }

    /// A snapshot as written by this version, by E7 (one space, then the tables) or by E5.5
    /// (no marker: one space): such a file opens as it is and is written in the current
    /// format by its next checkpoint.
    pub fn decode_snapshot(bytes: &[u8]) -> Result<Decoded> {
        let corrupt = |e: postcard::Error| Error::Corrupt("snapshot".into(), e.to_string());
        let Some(body) = bytes.strip_prefix(&SNAPSHOT_MAGIC[..]) else {
            let snap: Snapshot = postcard::from_bytes(bytes).map_err(corrupt)?;
            return Ok(Decoded { whole_rows: true, schema: SchemaMeta::default(), vectors: VectorsMeta::default(), spaces: vec![(0, snap, SpaceExtra::default(), SpaceExtra14::default())], tables: TablesMeta::default(), retrievals: Vec::new(), generations: Vec::new() });
        };
        match body.first() {
            Some(&SNAPSHOT_E7) => {
                let (snap, rest): (Snapshot, &[u8]) = postcard::take_from_bytes(&body[1..]).map_err(corrupt)?;
                let tables = postcard::from_bytes(rest).map_err(corrupt)?;
                Ok(Decoded { whole_rows: true, schema: SchemaMeta::default(), vectors: VectorsMeta::default(), spaces: vec![(0, snap, SpaceExtra::default(), SpaceExtra14::default())], tables, retrievals: Vec::new(), generations: Vec::new() })
            }
            Some(&v) if (SNAPSHOT_E8..=SNAPSHOT_VERSION).contains(&v) => {
                let (head, mut rest): (Head14, &[u8]) = if v >= SNAPSHOT_E14 {
                    postcard::take_from_bytes(&body[1..]).map_err(corrupt)?
                } else if v >= SNAPSHOT_E11 {
                    let (h, rest): (Head11, &[u8]) = postcard::take_from_bytes(&body[1..]).map_err(corrupt)?;
                    (Head14 { spaces: h.spaces, retrievals: h.retrievals, generations: h.generations, needs: Vec::new(), whole_rows: true }, rest)
                } else {
                    let (h, rest): (Head, &[u8]) = postcard::take_from_bytes(&body[1..]).map_err(corrupt)?;
                    (Head14 { spaces: h.spaces, retrievals: h.retrievals, generations: Vec::new(), needs: Vec::new(), whole_rows: true }, rest)
                };
                if let Some(name) = head.needs.iter().find(|n| ![NEEDS_SCHEMA, NEEDS_VECTORS].contains(&n.as_str())) {
                    return Err(Error::Invalid(format!("this file uses \"{name}\", which this Qsql does not know. Open it with the version that wrote it, or a newer one")));
                }
                let mut spaces = Vec::with_capacity(head.spaces.len());
                for id in head.spaces {
                    let (snap, r): (Snapshot, &[u8]) = postcard::take_from_bytes(rest).map_err(corrupt)?;
                    let (extra, r): (SpaceExtra, &[u8]) = postcard::take_from_bytes(r).map_err(corrupt)?;
                    let (extra14, r): (SpaceExtra14, &[u8]) = if v >= SNAPSHOT_E14 { postcard::take_from_bytes(r).map_err(corrupt)? } else { (SpaceExtra14::default(), r) };
                    rest = r;
                    spaces.push((id, snap, extra, extra14));
                }
                let (tables, mut rest) = postcard::take_from_bytes(rest).map_err(corrupt)?;
                let needs = |name: &str| head.needs.iter().any(|n| n == name);
                let mut schema = SchemaMeta::default();
                if needs(NEEDS_SCHEMA) {
                    (schema, rest) = postcard::take_from_bytes(rest).map_err(corrupt)?;
                }
                let vectors = if needs(NEEDS_VECTORS) { postcard::from_bytes(rest).map_err(corrupt)? } else { VectorsMeta::default() };
                Ok(Decoded { whole_rows: head.whole_rows, schema, vectors, spaces, tables, retrievals: head.retrievals, generations: head.generations })
            }
            Some(v) => Err(Error::Invalid(format!("this file's snapshot format is version {v}; this Qsql reads up to version {SNAPSHOT_VERSION}. Open it with the version that wrote it, or a newer one"))),
            None => Err(Error::Corrupt("snapshot".into(), "truncated".into())),
        }
    }

    /// The state a checkpoint recorded.
    pub fn restore(mut d: Decoded, store: Arc<Store>, keep: bool, layout: Layout) -> Result<Self> {
        let mut numbers: BTreeMap<u32, PagedMeta> = std::mem::take(&mut d.vectors.spaces).into_iter().collect();
        let mut tables = Tables::restore(store.clone(), d.tables, d.vectors, keep)?;
        tables.whole_rows = layout == Layout::BEFORE_E14;
        tables.catalog.set_schema_meta(d.schema)?;
        let mut spaces = BTreeMap::new();
        for (id, snap, extra, extra14) in d.spaces {
            let of_rows = match numbers.remove(&id) {
                None => None,
                Some(n) => {
                    let rows = match d.retrievals.iter().find(|r| r.id == id).map(|r| (r.table, &r.vectors)) {
                        Some((table, VectorSource::Column(c))) => tables.share(table, *c),
                        _ => None,
                    };
                    Some((n, rows.ok_or_else(|| Error::Corrupt("snapshot".into(), format!("space {id} refers to vectors no table has")))?))
                }
            };
            let mut sp = Space::restore(snap, extra, extra14, of_rows, store.clone(), keep)?;
            sp.id = id;
            spaces.insert(id, sp);
        }
        let base = spaces.get(&0).ok_or_else(|| Error::Corrupt("snapshot".into(), "no document space".into()))?;
        let (csn, ann_seed, members) = (base.csn, base.ann_seed, base.members.clone());
        for sp in spaces.values_mut() {
            sp.members = members.clone();
            sp.csn = csn;
        }
        for def in d.retrievals {
            if !spaces.contains_key(&def.id) || tables.catalog.by_id(def.table).is_none() {
                return Err(Error::Corrupt("snapshot".into(), format!("retrieval index {} without its space or table", def.name)));
            }
            tables.catalog.add_retrieval(def);
        }
        for (name, g) in d.generations {
            if g.members.iter().any(|m| tables.catalog.retrieval_by_id(m.id).is_none()) || !g.members.iter().any(|m| m.id == g.serving) {
                return Err(Error::Corrupt("snapshot".into(), format!("retrieval index {name}: a generation without its definition")));
            }
            tables.catalog.generations.insert(name, g);
        }
        Ok(State { csn, spaces, dropped: Vec::new(), tables, members, ann_seed, store, keep, warm_cap: WARM_DEFAULT, layout, whole_rows: d.whole_rows || layout == Layout::BEFORE_E14, bring_up: false })
    }

    /// Whether the file holds something laid out as before 0.14.0: a space (the documents', a
    /// retrieval index, a generation of one) that was made by such a version, vectors in the
    /// rows of a table, or possibly long rows.
    pub fn older_layouts(&self) -> bool {
        self.whole_rows || self.tables.vectors_in_rows() || self.spaces.values().any(|sp| sp.layout() != Layout::E14) || !self.to_refer().is_empty()
    }

    /// The indexes over a column of vectors that keep a copy of them, and need not: (space,
    /// table, column).
    fn to_refer(&self) -> Vec<(u32, u32, u32)> {
        let defs = self.tables.catalog.retrievals.values();
        let of_column = defs.filter_map(|d| if let VectorSource::Column(c) = d.vectors { Some((d.id, d.table, c)) } else { None });
        of_column.filter(|&(id, table, c)| self.tables.is_apart(table, c) && self.spaces.get(&id).is_some_and(|sp| !sp.vectors.are_of_rows())).collect()
    }

    /// The number of the vector of a row in its table, for an index that refers to it.
    fn number(tables: &Tables, def: &RetrievalDef, doc: &str) -> Result<Option<u32>> {
        let (Some(table), VectorSource::Column(c)) = (tables.catalog.by_id(def.table), &def.vectors) else { return Ok(None) };
        match crate::retrieval::key_of_name(table, doc) {
            Some(key) => tables.vector_number(def.table, &key, *c),
            None => Ok(None),
        }
    }

    /// Move the vectors of the tables together where that makes the file smaller (see
    /// `Arrays::pack`), in the indexes as well. Returns whether any was moved.
    pub fn pack_vectors(&mut self) -> Result<bool> {
        let moved = self.tables.pack_vectors()?;
        for (table, to) in &moved {
            for def in self.tables.catalog.retrievals_of(*table) {
                if let Some(sp) = self.spaces.get_mut(&def.id) {
                    let dim = sp.schema.dim as u32;
                    sp.vectors.renumber(&|n| to.get(&(dim, n)).copied())?;
                }
            }
        }
        Ok(!moved.is_empty())
    }

    /// Hold what the indexes say about their tables' rows against the rows.
    pub fn check_rows(&self) -> Result<()> {
        self.tables.check()?;
        for (id, sp) in &self.spaces {
            let mut texts = self.texts(*id)?;
            for s in sp.alive.ones() {
                texts.of(s)?;
            }
        }
        for (id, sp) in self.spaces.iter().filter(|(_, sp)| sp.vectors.are_of_rows()) {
            let def = self.tables.catalog.retrieval_by_id(*id).ok_or_else(|| Error::Corrupt(format!("retrieval space {id}"), "it has no definition".into()))?;
            for s in sp.alive.ones() {
                let name = sp.docs.name(sp.slot_meta(s)?.doc)?;
                let (has, row) = (sp.vectors.number(s as usize)?, State::number(&self.tables, def, &name)?);
                if row.unwrap_or(NONE) != has || sp.novec.contains(s) != row.is_none() {
                    return Err(Error::Corrupt(format!("retrieval index {}", def.name), format!("row {name} has the vector {row:?} and its chunk {has}")));
                }
            }
        }
        Ok(())
    }

    /// Have the next checkpoint write what is laid out as before E14 the way it is written
    /// now (`VACUUM` does). Returns whether there is something of the kind. If that
    /// checkpoint fails, what is in memory is no longer what the file holds in every part,
    /// and no other checkpoint may follow it.
    pub fn bring_up(&mut self) -> bool {
        self.bring_up = self.layout == Layout::E14 && self.older_layouts();
        self.bring_up
    }

    /// Write every changed page, run, body, row and chunk of every space and table through
    /// the checkpoint, release what was dropped, and return what the checkpoint records of
    /// the rest.
    pub fn checkpoint(&mut self, cp: &mut Checkpoint<'_>) -> Result<Vec<u8>> {
        for mut sp in self.dropped.drain(..) {
            sp.release(cp)?;
        }
        if std::mem::take(&mut self.bring_up) {
            // the indexes first: they read the rows as these are in the file
            for (id, sp) in &mut self.spaces {
                let Some(def) = self.tables.catalog.retrieval_by_id(*id) else {
                    sp.to_layout(cp, Layout::E14, &mut |_, _, _| Ok(None))?;
                    continue;
                };
                let tables = &self.tables;
                let mut last: Option<(String, String, Vec<std::ops::Range<usize>>)> = None;
                sp.to_layout(cp, Layout::E14, &mut |doc, ordinal, text| {
                    if last.as_ref().is_none_or(|l| l.0 != doc) {
                        let whole = row_parts(tables, def, doc, false, &HashMap::new())?.0;
                        let places = match def.chunking {
                            crate::table::Chunking::Whole => std::iter::once(0..whole.len()).collect(),
                            crate::table::Chunking::Chars { size, overlap } => crate::retrieval::split(&whole, size as usize, overlap as usize),
                        };
                        last = Some((doc.to_string(), whole, places));
                    }
                    let Some((_, whole, places)) = &last else { return Ok(None) };
                    // (a version that cut the text elsewhere: wherever the chunk lies in it)
                    let of_now = places.get(ordinal as usize).map(|r| r.start).filter(|&at| whole[at..].starts_with(text));
                    Ok(of_now.or_else(|| whole.find(text)).map(|at| (at as u32, text.len() as u32)))
                })?;
            }
            self.tables.set_vectors_apart(cp)?;
            self.tables.rest_only(cp)?;
            self.whole_rows = false;
            cp.close_slabs()?;
            for (id, table, column) in self.to_refer() {
                let (Some(rows), Some(def), Some(sp)) = (self.tables.share(table, column), self.tables.catalog.retrieval_by_id(id), self.spaces.get_mut(&id)) else { continue };
                sp.refer_to_rows(cp, rows, &|doc| State::number(&self.tables, def, doc))?;
            }
        }
        let schema = self.tables.catalog.schema_meta();
        let apart = self.tables.keeps_vectors_apart();
        let mut needs = Vec::new();
        if !schema.is_empty() {
            needs.push(NEEDS_SCHEMA.to_string());
        }
        if apart {
            needs.push(NEEDS_VECTORS.to_string());
        }
        let head = Head14 {
            spaces: self.spaces.keys().copied().collect(),
            retrievals: self.tables.catalog.retrievals.values().map(|d| (**d).clone()).collect(),
            generations: self.tables.catalog.generations.iter().map(|(n, g)| (n.clone(), g.clone())).collect(),
            needs,
            whole_rows: self.whole_rows,
        };
        let mut numbers = Vec::new();
        let mut out = SNAPSHOT_MAGIC.to_vec();
        out.push(SNAPSHOT_VERSION);
        out.extend(serialized(&head)?);
        for (id, sp) in &mut self.spaces {
            sp.csn = self.csn;
            let (mut snap, extra, extra14) = sp.checkpoint(cp)?;
            if let Some(n) = sp.vectors.meta(0).1 {
                numbers.push((*id, n));
            }
            if *id != 0 {
                // the memberships are the database's: written once, with the document space
                snap.members.clear();
            }
            out.extend(serialized(&snap)?);
            out.extend(serialized(&extra)?);
            out.extend(serialized(&extra14)?);
        }
        let _p = span(P::CpTables);
        out.extend(serialized(&self.tables.checkpoint(cp)?)?);
        if !schema.is_empty() {
            out.extend(serialized(&schema)?);
        }
        if apart {
            out.extend(serialized(&self.tables.vectors_meta(numbers)?)?);
        }
        Ok(out)
    }

    /// Under a memory budget: the bytes of decoded runs each space may keep for its queries.
    pub fn set_warm_cap(&mut self, bytes: usize) {
        if !self.keep {
            self.warm_cap = bytes;
            for sp in self.spaces.values_mut() {
                sp.warm_cap = bytes;
            }
        }
    }

    /// What this process has of its own that no checkpoint holds, from the state this one
    /// replaces (it was built from a newer checkpoint, which another process wrote): the
    /// temporary tables, the measurements of queries not saved yet, the share of the budget
    /// for decoded runs.
    pub fn carry_from(&mut self, old: &mut State) {
        self.tables.put_temps(old.tables.take_temps());
        for (id, sp) in self.spaces.iter_mut() {
            if let Some(o) = old.spaces.get(id) {
                if o.calib.lock().map(|c| c.unsaved > 0).unwrap_or(false) {
                    sp.calib = o.calib.clone();
                }
            }
        }
        let cap = old.warm_cap;
        self.set_warm_cap(cap);
    }

    /// The space the document API writes.
    pub fn base(&self) -> &Space {
        &self.spaces[&0]
    }

    pub fn space(&self, id: u32) -> Result<&Space> {
        self.spaces.get(&id).ok_or_else(|| Error::Invalid(format!("no retrieval space {id}")))
    }

    /// The texts of the chunks of a space.
    pub fn texts(&self, space: u32) -> Result<Texts<'_>> {
        Ok(Texts { tables: &self.tables, sp: self.space(space)?, def: self.tables.catalog.retrieval_by_id(space).map(|d| &**d), row: None })
    }

    /// What a replayed document has from its row (see `OfRow`): the text the index makes of
    /// it, and the vector of its vector column.
    ///
    /// `written`: rows, by table and key, that a commit not applied yet writes.
    pub fn row_parts(&self, space: u32, doc: &str, written: &HashMap<(u32, &[u8]), &[u8]>) -> Result<(String, Option<Vec<f32>>)> {
        let def = self.tables.catalog.retrieval_by_id(space).ok_or_else(|| Error::Corrupt("log".into(), format!("a row for the unknown retrieval index {space}")))?;
        row_parts(&self.tables, def, doc, true, written)
    }

    /// Up to `n` chunks of a space that wait for their embedding: (document, version,
    /// ordinal, text).
    pub fn waiting(&self, space: u32, n: usize) -> Result<Vec<(String, i64, u32, String)>> {
        let mut texts = self.texts(space)?;
        texts.sp.waiting(n)?.into_iter().map(|(doc, version, ordinal, s)| Ok((doc, version, ordinal, texts.of(s)?))).collect()
    }

    /// The text of each live chunk of a document with its vector (None while it has none):
    /// what a rewrite of the document can keep.
    pub fn doc_chunks(&self, space: u32, doc_id: &str) -> Result<Vec<(String, Option<Vec<f32>>)>> {
        let mut texts = self.texts(space)?;
        let sp = texts.sp;
        let chunk = |s: u32| {
            let v = if sp.novec.contains(s) { None } else { Some(sp.vectors.reader().row(s as usize)?.to_vec()) };
            Ok((texts.of(s)?, v))
        };
        sp.doc_slots(doc_id)?.into_iter().map(chunk).collect()
    }

    pub fn spaces(&self) -> impl Iterator<Item = (u32, &Space)> {
        self.spaces.iter().map(|(id, sp)| (*id, sp))
    }

    #[allow(dead_code)]
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        self.spaces.values_mut().for_each(|sp| sp.set_keep(keep));
        self.tables.set_keep(keep);
    }

    /// Bytes the engine holds in memory apart from the page pool: measured from the
    /// allocator, so it includes every column, map and dictionary as actually allocated.
    pub fn resident_bytes(&self) -> usize {
        crate::alloc::live_bytes().saturating_sub(self.store.pool_bytes())
    }

    /// The same, estimated from the structures' sizes (for comparison in status).
    pub fn estimated_resident_bytes(&self) -> usize {
        self.spaces.values().map(Space::estimated_resident_bytes).sum::<usize>() + self.tables.resident_bytes()
    }

    /// Bytes held only until the next checkpoint.
    pub fn dirty_bytes(&self) -> usize {
        self.spaces.values().map(Space::dirty_bytes).sum::<usize>() + self.tables.dirty_bytes()
    }

    /// Apply one committed operation. An operation for a space that is gone (late vectors
    /// for a dropped index) has nothing left to change.
    pub fn apply(&mut self, o: &SpaceOp) -> Result<()> {
        if let Op::Members(p, groups) = &o.op {
            // drop the spaces' references first, so the map is changed in place
            for sp in self.spaces.values_mut() {
                sp.members = Arc::default();
            }
            let members = Arc::make_mut(&mut self.members);
            let groups: BTreeSet<String> = groups.iter().cloned().collect();
            if groups.is_empty() {
                members.remove(p);
            } else {
                members.insert(p.clone(), groups);
            }
            for sp in self.spaces.values_mut() {
                sp.members = self.members.clone();
            }
            return Ok(());
        }
        let Some(sp) = self.spaces.get_mut(&o.space) else { return Ok(()) };
        let mut number = NONE;
        if let (Op::Put(d), true) = (&o.op, sp.vectors.are_of_rows()) {
            if let Some(def) = self.tables.catalog.retrieval_by_id(o.space) {
                number = State::number(&self.tables, def, &d.doc_id)?.unwrap_or(NONE);
            }
        }
        sp.apply_numbered(&o.op, number)
    }

    /// Apply one committed change to the tables; a retrieval index comes and goes with its
    /// space.
    /// `apply_table` of an operation the caller has no more use for (`Tables::apply_owned`).
    pub fn apply_table_owned(&mut self, op: TableOp) -> Result<()> {
        match op {
            TableOp::Put { .. } => self.tables.apply_owned(op),
            op => self.apply_table(&op),
        }
    }

    pub fn apply_table(&mut self, op: &TableOp) -> Result<()> {
        match op {
            TableOp::CreateRetrieval(def) | TableOp::CreateGeneration { def, .. } => {
                let table = self.tables.catalog.by_id(def.table).cloned().ok_or_else(|| Error::Corrupt("tables".into(), format!("retrieval index {} on a missing table", def.name)))?;
                let mut sp = Space::new(def.schema(&table)?, self.ann_seed, self.store.clone(), self.keep, self.layout)?;
                if let VectorSource::Column(c) = def.vectors {
                    if let Some(rows) = self.tables.share(def.table, c) {
                        sp.vectors = Vectors::of_rows(self.store.clone(), rows, self.keep);
                    }
                }
                sp.members = self.members.clone();
                sp.csn = self.csn;
                sp.id = def.id;
                if !self.keep {
                    sp.warm_cap = self.warm_cap;
                }
                self.spaces.insert(def.id, sp);
            }
            TableOp::DropRetrieval(id) | TableOp::DropGeneration { id, .. } => self.drop_space(*id),
            TableOp::DropTable(id) => {
                let gone: Vec<u32> = self.tables.catalog.retrievals_of(*id).map(|d| d.id).collect();
                gone.into_iter().for_each(|g| self.drop_space(g));
            }
            _ => {}
        }
        self.tables.apply(op)
    }

    fn drop_space(&mut self, id: u32) {
        if let Some(sp) = self.spaces.remove(&id) {
            self.dropped.push(sp);
        }
    }

    /// After a commit's operations: its number everywhere, and the indexes' upkeep.
    pub fn finish(&mut self, csn: u64, budget: usize) -> Result<()> {
        self.csn = csn;
        for sp in self.spaces.values_mut() {
            sp.csn = csn;
            sp.settled()?;
        }
        for sp in self.spaces.values_mut() {
            sp.maintain_ann(budget)?;
        }
        Ok(())
    }

    /// Choose each new chunk's partition before the commit is written (see `Space`).
    pub fn plan_partitions<'o>(&self, ops: impl Iterator<Item = &'o mut SpaceOp>) {
        let mut by: BTreeMap<u32, Vec<&mut PreparedChunk>> = BTreeMap::new();
        for o in ops {
            if let Op::Put(d) = &mut o.op {
                by.entry(o.space).or_default().extend(d.chunks.iter_mut());
            }
        }
        for (id, chunks) in by {
            if let Some(sp) = self.spaces.get(&id) {
                sp.plan_partitions(chunks);
            }
        }
    }
}

pub fn available_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |p| p.get()).min(MAX_THREADS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;

    impl Space {
        fn apply(&mut self, op: &Op) -> Result<()> {
            self.apply_numbered(op, NONE)
        }
    }

    fn store() -> Arc<Store> {
        Arc::new(Store::create(Arc::new(SimIo::new()), 256).unwrap())
    }

    /// The per-posting formula that `bm25` replaced, kept as the reference it must match bit
    /// for bit.
    fn reference(st: &Space, terms: &[String], allowed: &Bitmap) -> Vec<(u32, f64)> {
        use crate::lexical::{B, K1};
        let mut acc: HashMap<u32, f64> = HashMap::new();
        for term in terms {
            let Some(t) = st.terms.get(term.as_bytes()).unwrap() else { continue };
            let l = st.load_term(t).unwrap();
            let mut postings = Vec::new();
            l.walk(&st.store, |p| postings.push(p)).unwrap();
            for p in &postings {
                if !allowed.get(p.slot as usize) {
                    continue;
                }
                let sc = &st.stats[p.scope as usize];
                let (n, df) = (sc.n as f64, l.df(p.scope) as f64);
                let avg = sc.total_len as f64 / sc.n as f64;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                let tf = p.tf as f64;
                let norm = if avg > 0.0 { p.len as f64 / avg } else { 0.0 };
                *acc.entry(p.slot).or_insert(0.0) += idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * norm));
            }
        }
        let mut scored: Vec<(u32, f64)> = acc.into_iter().collect();
        scored.sort_unstable_by(|a, b| st.by_score_then_id(*a, *b, false));
        scored
    }

    fn rand(x: &mut u64) -> u64 {
        *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (*x ^ (*x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn doc(i: usize, version: i64, x: &mut u64) -> PreparedDoc {
        let words = ["alpha", "beta", "gamma", "delta"];
        let chunks = (0..1 + i % 3)
            .map(|o| {
                let mut terms: Vec<(String, u32)> = Vec::new();
                for w in words {
                    let tf = 1 + (rand(x) % 4) as u32;
                    if !rand(x).is_multiple_of(3) {
                        terms.push((w.to_string(), tf));
                    }
                }
                if i.is_multiple_of(97) {
                    terms.push(("rare".into(), 1));
                }
                terms.sort();
                let len = terms.iter().map(|t| t.1).sum::<u32>() + (rand(x) % 20) as u32;
                PreparedChunk { ordinal: o as u32, at: None, text: String::new(), vector: vec![o as f32, i as f32], terms: TermCounts::from_pairs(&terms, len), len, part: NONE }
            })
            .collect();
        PreparedDoc { doc_id: format!("d{i:04}"), version, tenant: format!("t{}", i % 3), acl: vec![], attrs: vec![], chunks, of_row: OfRow::Nothing }
    }

    fn checkpoint(st: &mut Space) -> (Snapshot, SpaceExtra, SpaceExtra14) {
        let store = st.store.clone();
        let mut cp = store.checkpoint();
        let (snap, extra, extra14) = st.checkpoint(&mut cp).unwrap();
        let rel = cp.finish(&serialized(&snap).unwrap(), st.csn).unwrap();
        store.release(rel);
        (snap, extra, extra14)
    }

    /// Both ways of keeping loaded pages, and both layouts: the one of before E14 is what
    /// the spaces of older files go on with.
    const WAYS: [(bool, Layout); 4] = [(true, Layout::E14), (false, Layout::E14), (true, Layout::BEFORE_E14), (false, Layout::BEFORE_E14)];

    #[test]
    fn a_snapshot_from_a_newer_version_is_refused_by_name() {
        let mut bytes = SNAPSHOT_MAGIC.to_vec();
        bytes.extend([SNAPSHOT_VERSION + 2, 1, 2, 3]);
        let e = match State::decode_snapshot(&bytes) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a snapshot of an unknown version decoded"),
        };
        assert!(e.contains("version 16") && e.contains("reads up to version 14"), "{e}");
        assert!(State::decode_snapshot(&SNAPSHOT_MAGIC).is_err());
    }

    #[test]
    fn pending_postings_sort_by_term_and_keep_their_order() {
        assert_eq!(std::mem::size_of::<Pending>(), 8);
        let mut x = 5u64;
        for (n, terms) in [(0usize, 1u64), (100, 50), (5000, 7), (5000, 3000), (200_000, 5_000_000), (50_000, 1 << 31)] {
            // the two other fields say which entry it was
            let mut v: Vec<Pending> = (0..n).map(|i| Pending { term: (rand(&mut x) % terms) as u32, tf: (i >> 16) as u16, chunk: i as u16 }).collect();
            let mut want = v.clone();
            want.sort_by_key(|e| e.term);
            sort_by_term(&mut v, &mut Vec::new());
            assert_eq!(v, want, "{n} entries over {terms} terms");
        }
    }

    /// A chunk's blob holds its terms, and its text or the place of it; it is made at its size.
    #[test]
    fn a_chunk_blob_holds_the_terms_and_the_text_or_its_place() {
        let mut x = 9u64;
        let mut ids = vec![7, 7, 7];
        for n in [0usize, 1, 2, 40, 700] {
            let terms: Vec<(u32, u32)> = (0..n).map(|_| ((rand(&mut x) % 3_000_000) as u32, 1 + (rand(&mut x) % 9) as u32)).collect();
            let text: String = (0..n * 2).map(|i| ["停課", "颱風", "a ", "路線"][i % 4]).collect();
            let with_text = Layout { chunk_blobs: 1, sized_term_rows: true };
            for (layout, at) in [(Layout::BEFORE_E14, None), (Layout::BEFORE_E14, Some((7, 9))), (with_text, Some((1, 2))), (Layout::E14, None), (Layout::E14, Some((0, 0))), (Layout::E14, Some((90_000, u32::MAX)))] {
                let parts = ChunkBlob::encode_parts(&terms, &text, at, layout, &mut ids).unwrap();
                if layout == Layout::BEFORE_E14 {
                    assert_eq!(parts, postcard::to_allocvec(&(&terms, &text)).unwrap());
                } else {
                    assert_eq!(parts.capacity(), parts.len(), "no room it does not use");
                }
                let back = ChunkBlob::decode(&parts, layout).unwrap();
                assert_eq!(back.text, at.filter(|_| layout == Layout::E14).map_or(ChunkText::Here(text.clone()), |(from, len)| ChunkText::At(from, len)));
                let mut want: Vec<u32> = terms.iter().map(|t| t.0).collect();
                let mut got: Vec<u32> = back.terms.iter().map(|t| t.0).collect();
                want.sort_unstable();
                got.sort_unstable();
                assert_eq!(got, want);
                if layout == Layout::BEFORE_E14 {
                    assert_eq!(back.terms, terms, "with their frequencies, in their order");
                }
            }
        }
    }

    /// A commit's changes are gathered in batches of 65,536 chunks at the most (an entry
    /// has 16 bits to say which chunk it belongs to): one of more chunks, and one document
    /// of more chunks, are applied in several batches and come out as if every operation had
    /// been applied by itself. So does the removal of that many chunks.
    #[test]
    fn a_commit_of_more_chunks_than_a_batch_holds() {
        const DOCS: usize = 70_000;
        const CHUNKS: usize = 66_000;
        let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
        let small = |i: usize, version: i64| {
            let terms = vec![(["alpha", "beta", "gamma"][i % 3].to_string(), 1 + (i % 4) as u32), (format!("w{}", i % 1000), 1)];
            let len = 3 + (i % 17) as u32;
            PreparedDoc { doc_id: format!("d{i:06}"), version, tenant: String::new(), acl: vec![], attrs: vec![], chunks: vec![PreparedChunk { ordinal: 0, at: None, text: format!("text {i}"), vector: vec![], terms: TermCounts::from_pairs(&terms, len), len, part: NONE }], of_row: OfRow::Nothing }
        };
        let long = |version: i64| {
            let chunks = (0..CHUNKS)
                .map(|o| {
                    let terms = vec![("long".to_string(), 1 + (o % 3) as u32), (format!("w{}", o % 1000), 2)];
                    PreparedChunk { ordinal: o as u32, at: None, text: String::new(), vector: vec![], terms: TermCounts::from_pairs(&terms, 5), len: 5, part: NONE }
                })
                .collect();
            PreparedDoc { doc_id: "long".into(), version, tenant: String::new(), acl: vec![], attrs: vec![], chunks, of_row: OfRow::Nothing }
        };
        for layout in [Layout::E14, Layout::BEFORE_E14] {
            // one space takes everything as one commit, the other applies each operation
            let mut whole = Space::new(schema.clone(), 1, store(), true, layout).unwrap();
            let mut single = Space::new(schema.clone(), 1, store(), true, layout).unwrap();
            let mut ops: Vec<Op> = (0..DOCS).map(|i| Op::Put(small(i, 1))).collect();
            ops.push(Op::Put(long(1)));
            // the long document again (its chunks removed, and as many added), every seventh
            // small one removed, every eleventh written again
            ops.push(Op::Put(long(2)));
            ops.extend((0..DOCS).step_by(7).map(|i| Op::Delete(format!("d{i:06}"))));
            ops.extend((0..DOCS).step_by(11).map(|i| Op::Put(small(i, 2))));
            for op in &ops {
                whole.apply(op).unwrap();
                single.apply(op).unwrap();
                single.settle().unwrap();
            }
            assert!(whole.pending_chunks.len() <= u16::MAX as usize + 1);
            whole.settled().unwrap();
            single.settled().unwrap();
            assert!(whole.pending.capacity() <= SETTLE_KEEP && whole.pending_chunks.capacity() <= SETTLE_KEEP / 16, "the buffers of a large commit go back");
            whole.check_lexical().unwrap();
            assert_eq!(whole.chunks(), single.chunks());
            let all = whole.alive.clone();
            let t = |ws: &[&str]| ws.iter().map(|w| w.to_string()).collect::<Vec<_>>();
            for terms in [t(&["alpha"]), t(&["long", "w7"]), t(&["beta", "gamma", "w999"]), t(&["w0"])] {
                let got = whole.lexical_ranked(&terms, &all).unwrap();
                assert!(!got.is_empty(), "{terms:?}");
                assert_eq!(got, single.lexical_ranked(&terms, &all).unwrap(), "{terms:?}");
                assert_eq!(got, reference(&whole, &terms, &all), "{terms:?}");
            }
            // and after a checkpoint, which writes the chunks' blobs as they were made
            checkpoint(&mut whole);
            whole.check_lexical().unwrap();
            let terms = t(&["long", "w7"]);
            assert_eq!(whole.lexical_ranked(&terms, &all).unwrap(), single.lexical_ranked(&terms, &all).unwrap());
            assert_eq!(whole.text(whole.slot_of("d000001#1#0").unwrap().unwrap()).unwrap(), "text 1");
        }
    }

    #[test]
    fn exact_top_k_matches_the_full_ranking() {
        let dim = 1024;
        let schema = Schema { dim, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
        for (keep, layout) in WAYS {
            let mut st = Space::new(schema.clone(), 1, store(), keep, layout).unwrap();
            let mut x = 3u64;
            let unif = |x: &mut u64| (rand(x) >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
            // clustered vectors with exact duplicates, so ties and tiny distances occur; large
            // enough for the threaded path
            let centres: Vec<Vec<f32>> = (0..8).map(|_| (0..dim).map(|_| unif(&mut x)).collect()).collect();
            let n = 6000;
            for i in 0..n {
                let c = &centres[i % 8];
                let v: Vec<f32> = if i % 50 == 0 { c.clone() } else { c.iter().map(|a| a + unif(&mut x) * 0.1).collect() };
                let chunk = PreparedChunk { ordinal: 0, at: None, text: String::new(), vector: v, terms: TermCounts::default(), len: 0, part: NONE };
                st.apply(&Op::Put(PreparedDoc { doc_id: format!("d{i:05}"), version: 1, tenant: "t".into(), acl: vec![], attrs: vec![], chunks: vec![chunk], of_row: OfRow::Nothing })).unwrap();
                st.settle().unwrap();
                if i == 4000 {
                    checkpoint(&mut st);
                }
            }
            let eligible: Vec<u32> = st.alive.ones().filter(|s| s % 7 != 0).collect();
            assert!(st.scan_threads(eligible.len()) > 1);
            for qi in 0..4 {
                let q: Vec<f32> = centres[qi].iter().map(|a| a + unif(&mut x) * 0.05).collect();
                let full = st.dense_ranked(&q, &eligible).unwrap();
                for k in [1usize, 10, 100, 1000, eligible.len() + 5] {
                    let (got, _, reranked) = st.dense_topk_traced(&q, k, &eligible).unwrap();
                    assert_eq!(got, full[..k.min(full.len())], "k={k}");
                    if k <= 100 {
                        assert!(reranked < eligible.len() / 4, "k={k}: {reranked} of {} re-ranked", eligible.len());
                    }
                }
            }
        }
    }

    #[test]
    fn bm25_matches_the_per_posting_formula_bit_for_bit() {
        let schema = Schema { dim: 2, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
        for (keep, layout) in WAYS {
            let mut st = Space::new(schema.clone(), 1, store(), keep, layout).unwrap();
            let mut x = 11u64;
            for i in 0..600 {
                st.apply(&Op::Put(doc(i, 1, &mut x))).unwrap();
                if i % 7 == 0 {
                    st.settle().unwrap();
                }
                if i == 300 {
                    checkpoint(&mut st);
                }
            }
            for i in (0..600).step_by(7) {
                st.apply(&Op::Delete(format!("d{i:04}"))).unwrap();
                st.settle().unwrap();
            }
            checkpoint(&mut st);
            for i in (0..600).step_by(11) {
                st.apply(&Op::Put(doc(i, 2, &mut x))).unwrap();
                if i % 5 == 0 {
                    st.settle().unwrap();
                }
            }
            st.settle().unwrap();
            let all = st.alive.clone();
            let some = Bitmap::from_fn(all.len(), |i| all.get(i) && !i.is_multiple_of(3));
            let t = |ws: &[&str]| ws.iter().map(|w| w.to_string()).collect::<Vec<_>>();
            let few = Bitmap::from_fn(all.len(), |i| all.get(i) && i.is_multiple_of(29));
            // "rare" alone, a mix where MaxScore makes the common words non-essential, a filter
            // sparse enough to lead the search, and a term that is not in the index
            for (terms, allowed) in [(t(&["rare"]), &all), (t(&["alpha", "beta", "rare"]), &all), (t(&["delta", "gamma"]), &some), (t(&["alpha", "beta", "gamma", "delta", "rare"]), &few), (t(&["nosuch"]), &all)] {
                let expected = reference(&st, &terms, allowed);
                assert_eq!(st.lexical_ranked(&terms, allowed).unwrap(), expected, "{terms:?}");
                let n = allowed.count();
                for k in [0, 1, 10, expected.len() + 5] {
                    let (got, stats) = st.lexical_topk(&terms, allowed, n, k).unwrap();
                    assert_eq!(got, expected[..k.min(expected.len())], "{terms:?} k={k}");
                    if k == 10 && expected.len() > 50 && terms.len() > 1 {
                        assert!(stats.scored < expected.len(), "{terms:?}: MaxScore scored every chunk ({stats:?})");
                    }
                }
                for (rank, (slot, score)) in expected.iter().enumerate().step_by(37) {
                    assert_eq!(st.lexical_rank(&terms, allowed, *slot).unwrap(), Some((rank + 1, *score)), "{terms:?} rank of slot {slot}");
                }
            }
            // the snapshot round-trips and the same answers come from the restored state
            let (snap, extra, extra14) = checkpoint(&mut st);
            let st2 = Space::restore(snap, extra, extra14, None, st.store.clone(), keep).unwrap();
            assert_eq!(st2.chunks(), st.chunks());
            assert_eq!(st2.docs(), st.docs());
            assert_eq!(st2.terms(), 5);
            let terms = t(&["alpha", "beta", "rare"]);
            assert_eq!(st2.lexical_ranked(&terms, &all).unwrap(), reference(&st, &terms, &all));
            assert_eq!(st2.lexical_indexed().unwrap().len(), st.chunks());
            assert_eq!(st2.base_rows().unwrap(), st.base_rows().unwrap());
            assert_eq!(st2.slot_of("d0011#2#0").unwrap(), st.slot_of("d0011#2#0").unwrap());
            assert!(st2.slot_of("d0011#2#0").unwrap().is_some());
            assert_eq!(st2.slot_of("d0007#1#0").unwrap(), None, "deleted");
            st2.check_ann().unwrap();
            // nothing per term or per document stays resident under a budget
            if !keep {
                assert!(st2.estimated_resident_bytes() < 64 * 1024, "{} bytes", st2.estimated_resident_bytes());
            }
            // a space laid out as before E14 written as now, with a change no checkpoint has
            // seen yet: what it answered it answers, and the checkpoint records it so
            let mut st2 = st2;
            let op = Op::Put(doc(900, 1, &mut x));
            st2.apply(&op).unwrap();
            st.apply(&op).unwrap();
            st2.settle().unwrap();
            st.settle().unwrap();
            let all = st.alive.clone();
            let store = st2.store.clone();
            let mut cp = store.checkpoint();
            st2.to_layout(&mut cp, Layout::E14, &mut |_, _, _| Ok(None)).unwrap();
            let (snap, extra, extra14) = st2.checkpoint(&mut cp).unwrap();
            let rel = cp.finish(&serialized(&snap).unwrap(), st2.csn).unwrap();
            store.release(rel);
            assert_eq!(extra14.layout, Layout::E14);
            for sp in [st2, Space::restore(snap, extra, extra14, None, store.clone(), keep).unwrap()] {
                assert_eq!((sp.layout(), sp.chunks(), sp.docs()), (Layout::E14, st.chunks(), st.docs()));
                for terms in [t(&["alpha", "beta", "rare"]), t(&["gamma"]), t(&["alpha", "delta"])] {
                    assert_eq!(sp.lexical_ranked(&terms, &all).unwrap(), reference(&st, &terms, &all), "{terms:?} after the space was written as now");
                }
                assert_eq!(sp.lexical_indexed().unwrap().len(), st.chunks());
                assert_eq!(sp.base_rows().unwrap(), st.base_rows().unwrap());
                sp.check_lexical().unwrap();
                sp.check_ann().unwrap();
                for s in sp.alive.ones() {
                    assert_eq!(sp.text(s).unwrap(), st.text(s).unwrap(), "the text of slot {s}");
                }
            }
        }
    }
}

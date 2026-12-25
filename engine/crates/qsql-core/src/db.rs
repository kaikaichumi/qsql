//! The database: one file (see `store`) holds a log of committed operations and checkpoints of
//! the derived state; an in-memory `State` holds the columns and maps and reads the large
//! structures (vectors, codes, posting runs, partition rows, chunk texts) from the file's page
//! pool under a memory budget, or keeps them once loaded without one.
//!
//! A write transaction stages prepared (already analyzed and validated) operations. Commit
//! picks each new chunk's partition, appends one log frame with one sync, and only then
//! applies the operations to `State` under its write lock, so readers never see a partial
//! transaction and a crash before the sync leaves no trace. A checkpoint (after a configured
//! amount of log, when the memory-only part outgrows its share of the budget, and on close)
//! writes the changed pages and blobs out of place and then a new superblock, so a crash
//! anywhere leaves the previous checkpoint intact; open reads the latest checkpoint and
//! replays the log after it, re-deriving the same structures deterministically.
//!
//! Approximate searches report an estimated recall measured by re-running a sample of them
//! exactly on a background thread (see `calibration`). A hybrid search runs the lexical and
//! the dense channel over the same eligible set and fuses them (see `fusion`); the fusion
//! profile a calibrated fusion reads is logged like a commit and kept in the snapshot.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::ann::{AnnResult, AnnStats, NONE};
use crate::bitmap::Bitmap;
use crate::calibration::{model, scaled, Bucket, Choice};
use crate::error::{Error, Result, STILL_OPEN};
use crate::fair::FairLock;
use crate::filter::Filter;
use crate::fusion::{self, Resolved};
use crate::prof::{span, P};
use crate::model::{AttrType, AttrValue, Channel, Details, DocumentInput, Fusion, FusionProfile, Hit, Plan, Query, Schema, SearchOutcome, StatsScope};
use crate::retrieval::{self, Embedder};
use crate::state::{Layout, OfRow, Op, PreparedChunk, PreparedDoc, Space, SpaceOp, State};
use crate::sql::OnFail;
use crate::store::coord::{Coord, OsCoord};
use crate::table::{Entries, Fill, Mark, Overlay, RetrievalDef, TableDef, TableOp, VectorSource, View};
use crate::store::io::{FileIo, Io};
use crate::store::{SparsePages, Store, StoreStats, PAGE, WAL_FRAME_HEADER};
use crate::text::Analyzer;

mod idle;
mod share;
pub use share::Sharing;

/// The format of the files this engine writes. E12 and E13 (0.12.0, 0.13.0) changed nothing
/// in the file: they write what 0.11.0 writes, and each opens the others' files. E14 opens
/// all of those, and what it has written none of them opens (they say so).
pub const FORMAT: &str = "qsql-e14/1";
/// Longest term kept, in bytes.
const MAX_TERM: usize = 1024;
const ANN_SEED: u64 = 0x5153_514C_4532_0001;
/// Splits and merges applied per commit (and per open).
const MAINTENANCE_BUDGET: usize = 256;
/// Eligible chunks an approximate search scans without improving its top k before stopping.
const MIN_PATIENCE: usize = 1024;
const PATIENCE_PER_K: usize = 16;
const SHADOW_QUEUE: usize = 256;
/// Recent approximate requests whose decision WHY NOT can replay.
const RECENT_SCALES: usize = 4096;
/// Candidates each channel of a hybrid search contributes, unless the query says otherwise.
const DEFAULT_WINDOW: usize = 50;
const UNMEASURED: &str =
    "this kind of approximate search has not been measured yet, so it is answered exactly while background searches measure it";
/// Log bytes between automatic checkpoints.
const CHECKPOINT_BYTES: u64 = 64 << 20;
/// A file is made smaller as a session that wrote to it closes, when at least this share of
/// its pages is free, and at least `CLOSE_FREE_MIN` pages (256 KiB); at most `CLOSE_MOVE_MAX` pages (256 MiB) are
/// moved at a time for it, so that closing stays a matter of a second. `VACUUM` has no such
/// limits. Free in this sense are also the pages of the log's segment but one
/// (`Store::log_gain`). (The least was a megabyte while every segment of the log was one:
/// a database of a few rows that had been written to for a while stayed at whatever the
/// log had come to, from a quarter of a megabyte to a whole one.)
const CLOSE_FREE_SHARE: f64 = 0.1;
const CLOSE_FREE_MIN: u32 = 16;
const CLOSE_MOVE_MAX: u32 = 16 * 1024;
/// In a file of at most this many pages (128 MiB) the close goes on for up to four rounds, not
/// two, while a tenth is free: what the second round moves can leave more free than it took.
const CLOSE_SMALL: u32 = 8 * 1024;
/// The most compacting checkpoints a `VACUUM` runs (it stops when one finds nothing to do).
const VACUUM_PASSES: usize = 8;
/// With fewer free pages than this and no room for a checkpoint's own snapshot and directory,
/// a compaction has nothing to gain.
const CHECKPOINT_PAGES_MIN: u32 = 4;
/// Under a budget, a checkpoint also runs when the memory-only changes exceed this share of it.
const DIRTY_SHARE: f64 = 0.25;
/// The page pool never gets less than this.
const MIN_POOL: usize = 4 << 20;
/// Vectors must fit one page in f32.
pub(crate) const MAX_DIM: usize = PAGE / 4;
/// Texts given to an embedding model in one call.
const EMBED_BATCH: usize = 64;
/// After a batch failed, texts are tried one at a time to find those the model cannot embed;
/// this many, spread over the batch from a place that changes at every round, go first, and
/// when all of them fail the model is asked for `CANARY` before any more of the batch is
/// tried (see `Core::embed_batch`).
const ALONE_BEFORE_GIVING_UP: usize = 3;
/// What a model is asked to embed when it has embedded nothing of a batch: its answer tells a
/// model that works and rejects those texts (they are marked as failed, the queue moves on)
/// from one that fails whatever it is sent (nothing is marked, everything waits).
const CANARY: &str = "hello";
/// A model that gave no answer to a query's text is not asked by queries for this long, and
/// for twice as long every time it gives none again, up to `QUERY_PAUSE_MAX`.
const QUERY_PAUSE: Duration = Duration::from_secs(1);
const QUERY_PAUSE_MAX: Duration = Duration::from_secs(30);
/// A switch embeds the chunks of the new generation that still wait when they are at most
/// this many (see `Core::catch_up`).
const CATCH_UP: u64 = 4 * EMBED_BATCH as u64;
/// Query texts whose vectors are remembered.
const QUERY_CACHE: usize = 1024;
/// The background thread waits this long before it looks for more chunks, once it has caught
/// up with the writers (see `Core::embed_round`).
const GATHER: Duration = Duration::from_millis(10);

/// Committed log frames as (csn, payload), oldest first.
pub type LogFrames = Vec<(u64, Vec<u8>)>;

/// How a database is opened.
#[derive(Clone, Default)]
pub struct Options {
    /// Bytes the open database may hold in memory: the page pool plus the resident columns
    /// and maps. None (the default of this structure) keeps everything loaded in memory. The
    /// Python package and the server give a database `machine::default_memory_budget()`
    /// unless they are told otherwise.
    pub memory_budget: Option<usize>,
    /// Log bytes between automatic checkpoints (default 64 MiB).
    pub checkpoint_bytes: Option<u64>,
    /// The I/O backend; None uses the file at the given path.
    pub io: Option<Arc<dyn Io>>,
    /// Bytes of committed log kept after a checkpoint for replicas (`log_since`); 0 frees it.
    pub log_retain_bytes: u64,
    /// Open as a replica: no transactions of its own, commits arrive through `apply_log`.
    pub read_only: bool,
    /// Leave chunks that wait for an asynchronous embedding model to the host: no background
    /// thread embeds them, `embed_pending` does when it is called.
    pub manual_embedding: bool,
    /// Embedding models to register under these names as the database opens (the same as
    /// `register_embedder` right after).
    pub embedders: Vec<(String, Arc<dyn Embedder>)>,
    /// How long a thread waits for the write transaction another thread holds before its
    /// statement fails as busy (default 5 seconds).
    pub busy_timeout: Option<Duration>,
    /// Leave the free pages in the file when it is closed (see `Core::vacuum`); by default a
    /// file of which a tenth or more is free (`CLOSE_FREE_SHARE`) is made smaller as it closes,
    /// if the session wrote to it (one that only read leaves any file as it is).
    pub keep_free_pages: bool,
    /// Write what is made from here on (a new database's documents, a retrieval index, a
    /// generation of one) in the layouts of before E14. For the tests of those layouts, which
    /// the spaces of files written by earlier versions go on with; the file is still one that
    /// those versions refuse.
    #[doc(hidden)]
    pub layouts_before_e14: bool,
    /// Whether the file may be open in other processes at the same time (see
    /// `store::coord`); None: yes, unless it lies on a network file system, where it is
    /// one process's at a time. Databases in memory and files given an `io` of their own are
    /// never shared.
    #[doc(hidden)]
    pub processes: Option<bool>,
    /// The locks and the shared memory of a simulated machine (`store::coord::SimCoord`),
    /// with `io` the simulated file they share: for the simulations of several processes.
    #[doc(hidden)]
    pub coord: Option<Arc<dyn Coord>>,
}

/// See `Options.busy_timeout`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// A thread that waits for the write transaction looks this often whether the thread that
/// holds it has ended (`Txn::abandoned`): a thread that ends wakes nobody.
const LOOK_FOR_ABANDONED: Duration = Duration::from_millis(50);

static OWNERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 32);

thread_local! {
    /// This thread as an owner of transactions.
    static THREAD: u64 = OWNERS.fetch_add(1, Atomic::Relaxed);
    /// The owner this thread acts for (`acting_as`).
    static ACTING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Dropped when this thread ends: what a transaction it began looks at to tell that the
    /// thread is no longer there to end it (`Txn::abandoned`).
    static ALIVE: Arc<()> = Arc::new(());
}

/// Who the calling thread is to the write transaction: a transaction belongs to the thread
/// that began it (E13). Before, the one transaction of a database belonged to whoever called:
/// a statement from another thread ran inside it, was committed or rolled back with it, and
/// had returned before either.
fn me() -> u64 {
    ACTING.with(|a| a.get()).unwrap_or_else(|| THREAD.with(|t| *t))
}

/// Run `f` as transaction owner `owner` instead of as the calling thread: for a host that
/// keeps its own sessions and serves one of them from several threads (the server does; its
/// sessions are its own business, so it acts as one owner throughout). Owners below 2^32 are
/// the host's to choose; threads get theirs above.
pub fn acting_as<T>(owner: u64, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTING.with(|a| a.set(self.0));
        }
    }
    let _restore = Restore(ACTING.with(|a| a.replace(Some(owner))));
    f()
}

/// The number the next opened database gets.
static DATABASES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Under a memory budget, each retrieval space may keep one part in this many of it as
/// decoded posting runs.
const WARM_SHARE: usize = 32;

/// One logged operation, as replayed on open.
#[derive(Serialize, Deserialize)]
enum LogOp {
    Put { doc_id: String, version: i64, tenant: String, acl: Vec<String>, attrs: Vec<AttrValue>, chunks: Vec<(u32, String, Vec<f32>)> },
    Delete(String),
    Grant(String, String),
    Revoke(String, String),
    Members(String, Vec<String>),
    FusionProfile(Option<String>),
    /// A change to the relational tables (E7).
    Table(TableOp),
    /// A document operation (Put, Delete, Grant, Revoke, FusionProfile) in the space of a
    /// retrieval index (E8); the operations above without it are the document space's.
    In(u32, Box<LogOp>),
    /// Vectors that arrived for chunks stored without one: space, then (document, version,
    /// ordinal, vector).
    Vectors(u32, Vec<(String, i64, u32, Vec<f32>)>),
    /// Chunks whose embedding failed, and why.
    Failed(u32, Vec<(String, i64, u32)>, String),
    /// The space's failed chunks wait for an embedding again.
    Retry(u32),
    /// A document's ACL and attributes change in place: space, document, groups, attributes.
    Meta(u32, String, Vec<String>, Vec<AttrValue>),
    /// A Put in the space of a retrieval index whose chunks lie in the text of the row it was
    /// made of (0.14.0): where each does (first byte, length), and its vector unless the row
    /// has it too (`OfRow`). The row is the one committed before, or by this commit.
    Row { space: u32, doc_id: String, version: i64, tenant: String, acl: Vec<String>, attrs: Vec<AttrValue>, chunks: Vec<(u32, u32, Vec<f32>)> },
}

/// A `LogOp` as a commit writes it: the same bytes, from the commit's own rows, texts and
/// vectors instead of a copy of them (see `Core::log_step`). The two are held against each
/// other by the test `a_commit_is_logged_as_it_is_replayed`: a kind added to one belongs in
/// the other at the same place.
#[derive(Serialize)]
enum LogRef<'a> {
    Put { doc_id: &'a str, version: i64, tenant: &'a str, acl: &'a [String], attrs: &'a [AttrValue], chunks: Vec<(u32, &'a str, &'a [f32])> },
    Delete(&'a str),
    Grant(&'a str, &'a str),
    Revoke(&'a str, &'a str),
    Members(&'a str, &'a [String]),
    FusionProfile(Option<&'a str>),
    Table(&'a TableOp),
    In(u32, Box<LogRef<'a>>),
    Vectors(u32, &'a [(String, i64, u32, Vec<f32>)]),
    Failed(u32, &'a [(String, i64, u32)], &'a str),
    Retry(u32),
    Meta(u32, &'a str, &'a [String], &'a [AttrValue]),
    Row { space: u32, doc_id: &'a str, version: i64, tenant: &'a str, acl: &'a [String], attrs: &'a [AttrValue], chunks: Vec<(u32, u32, &'a [f32])> },
}

/// One operation of a commit, in the order the commit logs and applies them. A commit of
/// rows holds one for each of them, and passes them on several times: a document's operation,
/// which is some three times as large as a row's, lies apart.
enum Step {
    Space(Box<SpaceOp>),
    Table(TableOp),
}

/// Choose the partitions of the new chunks of a commit (see `State::plan_partitions`).
fn plan(state: &State, steps: &mut [Step]) {
    state.plan_partitions(steps.iter_mut().filter_map(|s| match s {
        Step::Space(o) => Some(&mut **o),
        Step::Table(_) => None,
    }));
}

/// A commit ready to apply to the state it was prepared from.
struct Prepared {
    steps: Vec<Step>,
    /// What a logged commit that also changes definitions says of its rows' documents: they
    /// are made from the rows and the definitions as `steps` leave them. (A commit of rows
    /// alone has nothing here: its documents are among the steps.)
    rows: Vec<LogOp>,
    /// The index entries of the rows among `steps`, where the transaction that commits
    /// worked them out (`table::Entries`).
    entries: Entries,
}

impl From<Vec<Step>> for Prepared {
    fn from(steps: Vec<Step>) -> Prepared {
        Prepared { steps, rows: Vec::new(), entries: Entries::default() }
    }
}

/// Apply a commit's operations. Each is let go as soon as the state holds what it brought:
/// the state takes its own copy of the rows and the documents, and a large commit used to
/// lie in memory twice until the last of it was applied.
fn apply_steps(state: &mut State, commit: Prepared, csn: u64) -> Result<()> {
    state.tables.take_entries(commit.entries)?;
    let applied = apply_each(state, commit.steps);
    state.tables.entries_taken();
    applied?;
    if !commit.rows.is_empty() {
        let steps = documents_of_rows(state, commit.rows, &HashMap::new())?;
        apply_each(state, planned(state, steps)?)?;
    }
    let _p = span(P::Finish);
    state.finish(csn, MAINTENANCE_BUDGET)
}

fn apply_each(state: &mut State, steps: Vec<Step>) -> Result<()> {
    for s in steps {
        match s {
            Step::Space(o) => state.apply(&o)?,
            Step::Table(t) => {
                let _p = span(P::TableApply);
                state.apply_table_owned(t)?
            }
        }
    }
    Ok(())
}

/// The open write transaction: staged document operations, and the table changes its own
/// statements read through.
pub(crate) struct Txn {
    /// See `me`.
    owner: u64,
    /// The thread that began it (its `ALIVE`), when the transaction belongs to that thread.
    /// None for the transaction of a host that names the owner itself (`acting_as`): any of
    /// its threads may end that one.
    thread: Option<Weak<()>>,
    ops: Vec<Op>,
    pub(crate) overlay: Overlay,
    /// The savepoints that are open, the innermost last: the name, the place to go back to,
    /// and how many document operations there were.
    savepoints: Vec<(String, Mark, usize)>,
    /// It was begun by SAVEPOINT: releasing the first one commits it.
    by_savepoint: bool,
}

impl Txn {
    /// Whether the thread this transaction belongs to has ended without ending it. Nobody is
    /// left who could commit it or take it back, so it is taken back (`Core::end_abandoned`).
    /// It used to stay: every write of another thread then waited for the busy timeout and
    /// failed, until the process ended.
    fn abandoned(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| t.strong_count() == 0)
    }

    /// Where the latest savepoint of this name is.
    fn place(&self, name: &str) -> Result<usize> {
        self.savepoints.iter().rposition(|(n, ..)| n.eq_ignore_ascii_case(name)).ok_or_else(|| Error::Invalid(format!("no such savepoint: {name}")))
    }
}

/// The log frame of a commit: its operations, written once and at their size, behind the
/// room the store's header takes (`Store::wal_append_frame`). The operations are read where
/// they lie. On the way to a frame of 90 MiB (5,000 rows with vectors of 2048) a commit used
/// to take 286 MiB more: a copy of every operation and a buffer that doubled until it held
/// them, which was then copied into the frame.
///
/// A row that is put or deleted, which is what most commits consist of, is written here as
/// the bytes it comes to (`row_logged`): the serializer writes a key and a row one byte at a
/// time, and went through every operation twice, once to learn the frame's size.
fn encode_frame(steps: &[Step]) -> Vec<u8> {
    let sized = |s: &Step| match row_logged(s) {
        Some((_, key, row)) => 2 + varint_len(row_table(s) as u64) + varint_len(key.len() as u64) + key.len() + row.map_or(0, |r| varint_len(r.len() as u64) + r.len()),
        None => postcard::experimental::serialized_size(&Core::log_step(s)).expect("in-memory serialization cannot fail"),
    };
    let size = varint_len(steps.len() as u64) + steps.iter().map(sized).sum::<usize>();
    let mut frame = Vec::with_capacity(WAL_FRAME_HEADER + size);
    frame.resize(WAL_FRAME_HEADER, 0);
    // a list is its length and then its members
    varint(&mut frame, steps.len() as u64);
    for s in steps {
        match row_logged(s) {
            Some((kind, key, row)) => {
                frame.extend_from_slice(&[LOGGED_TABLE, kind]);
                varint(&mut frame, row_table(s) as u64);
                for bytes in std::iter::once(key).chain(row) {
                    varint(&mut frame, bytes.len() as u64);
                    frame.extend_from_slice(bytes);
                }
            }
            None => frame = postcard::to_extend(&Core::log_step(s), frame).expect("in-memory serialization cannot fail"),
        }
    }
    debug_assert_eq!(frame.len(), WAL_FRAME_HEADER + size);
    frame
}

/// Where `LogOp::Table` stands among the kinds of a logged operation, and `TableOp::Put` and
/// `TableOp::Delete` among those of a table's: what the log says first of each. (The test
/// `a_commit_is_logged_as_it_is_replayed` holds them to what the serializer writes.)
const LOGGED_TABLE: u8 = 6;
const LOGGED_PUT: u8 = 5;
const LOGGED_DELETE: u8 = 6;

/// A step that puts or deletes a row: which of the two, its key, and the row that is put.
fn row_logged(step: &Step) -> Option<(u8, &[u8], Option<&[u8]>)> {
    match step {
        Step::Table(TableOp::Put { key, row, .. }) => Some((LOGGED_PUT, key, Some(row))),
        Step::Table(TableOp::Delete { key, .. }) => Some((LOGGED_DELETE, key, None)),
        _ => None,
    }
}

fn row_table(step: &Step) -> u32 {
    match step {
        Step::Table(TableOp::Put { table, .. } | TableOp::Delete { table, .. }) => *table,
        _ => 0,
    }
}

/// A number as the log holds it: seven bits a byte, the low ones first.
fn varint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push(x as u8 | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

fn varint_len(x: u64) -> usize {
    (70 - (x | 1).leading_zeros() as usize) / 7
}

fn decode<'a, T: Deserialize<'a>>(what: &str, bytes: &'a [u8]) -> Result<T> {
    postcard::from_bytes(bytes).map_err(|e| Error::Corrupt(what.to_string(), e.to_string()))
}

/// Eligible chunks an approximate search may scan without improving its top k before stopping.
pub fn patience(target: f64, k: usize) -> usize {
    let base = MIN_PATIENCE.max(PATIENCE_PER_K * k) as f64;
    (base * (1.0 / (1.0 - target)).ln() / 20f64.ln()).ceil().max(1.0) as usize
}

/// How far past its last improvement, relative to where that improvement happened, a search
/// keeps scanning. If the scan order carried no information, the top k of the first x(1 + β)
/// candidates would all lie in the first x with probability about (1 + β)^−k. A scan of N
/// eligible chunks improves its top k about k·ln(1 + N/k) times, and each improvement opens a
/// new window, so the per-window probability is 1 − target divided by that count.
///
/// E3 keeps a quarter of that (BETA_SHARE). The bound guards each search on its own against
/// neighbours scattered at random; since the calibration learns, per kind of search, how far
/// scans must go, the full bound only lengthened the searches whose last improvement came
/// late: on the Cohere wiki vectors it made the slowest 1% of k = 10 searches scan half of
/// the eligible chunks (a quarter: 17–24%; none: 13–15%), at the same mean recall.
pub fn beta(target: f64, k: usize, eligible: usize) -> f64 {
    let k = k.max(1) as f64;
    let windows = (k * (1.0 + eligible as f64 / k).ln()).max(1.0);
    BETA_SHARE * (((1.0 - target) / windows).powf(-1.0 / k) - 1.0).min(1e6)
}

const BETA_SHARE: f64 = 0.25;

#[derive(Clone, Debug, Serialize)]
pub struct AnnStatus {
    pub partitions: usize,
    pub indexed: usize,
    pub largest_partition: usize,
    #[serde(flatten)]
    pub maintenance: AnnStats,
    pub calibration_samples: u64,
    pub shadow_dropped: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct StorageStatus {
    /// Pages of the file, pages in use, and the page pool's size and budget.
    pub pages: u32,
    pub used_pages: u32,
    pub pool_pages: usize,
    pub pool_budget_pages: usize,
    pub pool_hits: u64,
    pub pool_misses: u64,
    /// Checkpoints written by this session and the sequence of the latest one in the file.
    pub checkpoints: u64,
    pub checkpoint_seq: u64,
    pub wal_bytes_since_checkpoint: u64,
    /// Bytes the engine holds apart from the pool (measured from the allocator), the same
    /// estimated from the structures' sizes, the part only a checkpoint can drop, and the
    /// configured budget.
    pub resident_bytes: usize,
    pub estimated_resident_bytes: usize,
    pub dirty_bytes: usize,
    pub memory_budget: Option<usize>,
    /// Failed checkpoints; commits are durable in the log regardless.
    pub checkpoint_errors: u64,
    /// The file holds a retrieval index, documents or long rows laid out as a version before
    /// 0.14.0 wrote them. `VACUUM` writes them as this version does, which takes less room.
    pub older_layouts: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub format: &'static str,
    pub csn: u64,
    pub documents: usize,
    pub chunks: usize,
    /// Distinct terms ever indexed (the vocabulary on disk).
    pub terms: usize,
    pub dim: usize,
    pub analyzer: String,
    pub stats_scope: StatsScope,
    /// Live chunks whose non-empty text analyzed to zero terms.
    pub empty_token_chunks: usize,
    /// Mean ‖x̂ − x‖ of the int8 copy over the live chunks: half the width of its distance
    /// bound, which decides how many chunks an exact scan re-ranks in f32.
    pub int8_mean_err: f64,
    pub ann: AnnStatus,
    pub storage: StorageStatus,
    /// The installed fusion profile, as written.
    pub fusion_profile: Option<serde_json::Value>,
    /// The retrieval indexes over tables.
    pub retrieval: Vec<RetrievalStatus>,
}

/// One retrieval index over a table.
#[derive(Clone, Debug, Serialize)]
pub struct RetrievalStatus {
    pub name: String,
    pub table: String,
    /// Rows with at least one chunk, and chunks.
    pub documents: usize,
    pub chunks: usize,
    pub terms: usize,
    pub dim: usize,
    pub analyzer: String,
    /// Where the vectors come from: "none", "column", "model" or "model (async)".
    pub vectors: &'static str,
    pub model: Option<String>,
    /// Whether that model is registered in this process.
    pub model_registered: bool,
    /// Chunks by the state of their embedding: with a vector, waiting for one, given up on.
    pub current: u64,
    pub pending: u64,
    pub failed: u64,
    /// Why the model embeds nothing now, or else why the chunks marked as failed last were
    /// (None when no chunk is marked).
    pub last_error: Option<String>,
    pub fusion_profile: Option<serde_json::Value>,
    /// Live chunks whose non-empty text analyzed to zero terms.
    pub empty_token_chunks: usize,
    /// Which generation of the index this is (E11), and what it does: "serving" answers the
    /// index's queries; "building" is being filled or embedded; "ready" is complete and
    /// waits for the switch; "previous" answered before and is kept to go back to.
    pub generation: u32,
    pub role: &'static str,
    /// Rows of the table, and how many of them the filling of this generation has passed.
    pub rows_total: u64,
    pub rows_done: u64,
    /// Seconds of background work until a generation being built is complete: the rows left
    /// at the pace rows were filled so far, plus the chunks left at the pace chunks were
    /// embedded so far, both as measured in this process. None when nothing is left, or
    /// nothing of a kind that is left was done yet.
    pub eta_seconds: Option<f64>,
    /// What the background work asked of the model in this process: calls, texts and their
    /// characters (a measure of the cost of a remote model).
    pub model_calls: u64,
    pub model_texts: u64,
    pub model_chars: u64,
}

/// The background work this process did on one generation: the time spent filling rows and
/// the time spent embedding chunks, each with what it achieved (the two have very different
/// paces), and what the model was asked.
#[derive(Clone, Copy, Default)]
struct Pace {
    fill_secs: f64,
    fill_rows: u64,
    embed_secs: f64,
    embed_chunks: u64,
    calls: u64,
    texts: u64,
    chars: u64,
}

/// What `embed_pending` did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct EmbedProgress {
    /// Rows of tables passed while filling new generations.
    pub filled: usize,
    /// Chunks that got their vector.
    pub embedded: usize,
    /// Chunks the model could not embed while it embedded others: marked as failed.
    pub failed: usize,
    /// Chunks still waiting in indexes whose model is registered here.
    pub waiting: u64,
    /// A model failed for everything it was given: it looks unreachable, and nothing was
    /// marked as failed.
    pub outage: bool,
}

/// A model that gave no answer to a query's text (see `Core::embed_query`).
struct Unanswered {
    error: String,
    /// How long queries leave it alone after it last gave no answer.
    pause: Duration,
    /// No query asks it before.
    until: Instant,
    /// A query is asking it again right now: the others do not wait for the same answer.
    asking: bool,
}

struct ShadowJob {
    space: u32,
    csn: u64,
    bucket: Bucket,
    k: usize,
    vector: Vec<f32>,
    principal: Option<String>,
    filter: Option<Filter>,
    /// A join's restriction of the eligible chunks.
    extra: Option<Arc<Bitmap>>,
    /// The stopping rule's unscaled patience and β for this search.
    patience: usize,
    beta: f64,
}

/// Re-run sampled approximate searches in the background: the exact answer and the scan's full
/// trajectory give the recall the search would have reached at every stopping scale (see
/// `calibration`). A job whose data changed since the search is dropped: it would be measured
/// against other data.
fn shadow_worker(state: Arc<RwLock<State>>, rx: Receiver<ShadowJob>) {
    while let Ok(job) = rx.recv() {
        let st = state.read().unwrap();
        let Ok(sp) = st.space(job.space) else { continue };
        let measured = (sp.csn == job.csn).then(|| {
            sp.eligible_with(job.principal.as_deref(), job.filter.as_ref(), job.extra.as_deref()).and_then(|eligible| sp.recall_curve(&job.vector, job.k, &sp.with_vectors(&eligible), job.patience, job.beta))
        });
        let mut c = sp.calib.lock().unwrap();
        match measured {
            Some(Ok(Some(curve))) => c.record(job.bucket, &curve),
            Some(Ok(None)) => {}
            _ => c.dropped += 1,
        }
    }
}

struct DenseAnswer {
    hits: Vec<(u32, f64)>,
    plan: Plan,
    strategy: String,
    /// The approximate search, if the answer came from one.
    ann: Option<AnnResult>,
    /// For an approximate request that a background search can measure: its kind and the
    /// stopping rule's unscaled patience and β. Requests the cost model answered exactly are
    /// measured too, or a kind priced out at the default scale would never learn its own.
    sample: Option<(Bucket, usize, f64)>,
    /// How an approximate request was answered, for replaying it (see `Decision`).
    decision: Option<Decision>,
}

/// How an approximate request was answered: by scanning the index at this stopping scale, or
/// (None) exactly. The calibration and the cost model's moving averages may change between a
/// search and a WHY NOT about it, and the explanation must replay the answer the caller got.
type Decision = Option<f64>;

/// The decisions of recent approximate requests, by request; only valid at the same CSN.
#[derive(Default)]
struct RecentDecisions {
    map: HashMap<u64, (u64, Decision)>,
    order: VecDeque<u64>,
}

impl RecentDecisions {
    fn put(&mut self, key: u64, csn: u64, decision: Decision) {
        if self.map.insert(key, (csn, decision)).is_none() {
            self.order.push_back(key);
            if self.order.len() > RECENT_SCALES {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
    }

    fn get(&self, key: u64, csn: u64) -> Option<Decision> {
        self.map.get(&key).filter(|(c, _)| *c == csn).map(|(_, d)| *d)
    }
}

/// Identifies a dense request for `RecentDecisions`.
fn fingerprint(space: u32, q: &Query, extra: Option<&Arc<Bitmap>>) -> u64 {
    let mut h = DefaultHasher::new();
    space.hash(&mut h);
    if let Some(x) = extra {
        x.count().hash(&mut h);
        x.ones().take(64).for_each(|s| s.hash(&mut h));
    }
    q.k.hash(&mut h);
    q.approx.map(f64::to_bits).hash(&mut h);
    q.principal.hash(&mut h);
    for x in q.vector.iter().flatten() {
        x.to_bits().hash(&mut h);
    }
    format!("{:?}", q.filter).hash(&mut h);
    h.finish()
}

/// Wakes the thread that embeds waiting chunks: (there may be work, stop).
type Signal = Arc<(Mutex<(bool, bool)>, Condvar)>;

/// The engine behind an open database. `Database` owns it together with the background
/// embedding thread; every method here is called through a `Database`.
pub struct Core {
    path: PathBuf,
    store: Arc<Store>,
    /// The document space's analyzer.
    analyzer: Analyzer,
    state: Arc<RwLock<State>>,
    shadow: Option<SyncSender<ShadowJob>>,
    worker: Option<JoinHandle<()>>,
    txn: Mutex<Option<Txn>>,
    /// Signalled when the write transaction ends: the threads waiting to begin theirs.
    txn_over: Condvar,
    /// The calls of `begin` that wait for the write transaction, in the order they came:
    /// (the number the next one gets, the numbers that wait). The transaction goes to the
    /// first of them, and a call that finds others waiting waits behind them even when the
    /// transaction is free at that moment: that is the moment after a commit, when the
    /// thread that has just committed asks again and those it kept waiting are still waking
    /// up (see `FairLock`, which does the same for the commit lock).
    txn_line: Mutex<(u64, VecDeque<u64>)>,
    /// Milliseconds.
    busy_timeout: std::sync::atomic::AtomicU64,
    /// A number no other open database of this process has.
    pub(crate) id: u64,
    /// The settings of who runs SQL without a session of their own.
    pub(crate) session: crate::sql::Session,
    /// SQL texts already parsed.
    pub(crate) parsed: crate::sql::Parsed,
    /// The functions programs gave to SQL.
    pub(crate) functions: crate::sql::Functions,
    /// One commit at a time, in the order they asked (see `FairLock` for why the order).
    commit_lock: FairLock,
    recent: Mutex<RecentDecisions>,
    memory_budget: Option<usize>,
    checkpoint_bytes: u64,
    keep_free_pages: bool,
    read_only: bool,
    checkpoint_errors: Mutex<u64>,
    /// Set when the in-memory state may no longer match the log (a failure while applying a
    /// durable commit): every operation fails until the file is reopened.
    poisoned: AtomicBool,
    /// The embedding models registered in this process, by name.
    embedders: RwLock<HashMap<String, Arc<dyn Embedder>>>,
    signal: Signal,
    /// Per retrieval index: why its model last failed for everything it was given.
    outages: Mutex<HashMap<u32, String>>,
    /// Picks where the probes of the next failed batch look (see `embed_batch`): one more at
    /// every failed batch, from a random start at every opening of the file.
    probe_rounds: std::sync::atomic::AtomicU64,
    /// The models, by name, that gave no answer to the last query text they were asked for.
    unanswered: Mutex<HashMap<String, Unanswered>>,
    /// Per generation (see `Pace`).
    pace: Mutex<HashMap<u32, Pace>>,
    /// Vectors of recent query texts, by (model, text).
    query_vectors: Mutex<HashMap<(String, String), Vec<f32>>>,
    /// The retrieval indexes (generations) whose waiting chunks a thread is embedding now;
    /// `embedded` is signalled when one is released. See `embed_batch`.
    embedding_now: Mutex<HashSet<u32>>,
    embedded: Condvar,
    /// How the spaces made from here on are written (a state built anew needs it).
    layout: Layout,
    /// The other processes that have the file open, and how to keep up with them; None for
    /// a file this process has alone.
    share: Option<share::Share>,
    idle: idle::Idle,
}

/// A retrieval index claimed for embedding (`Core::claim_embedding`); released when dropped,
/// also when the model call or the commit fails.
struct EmbedClaim<'a> {
    core: &'a Core,
    id: u32,
    /// The index's claim among the processes of a shared file is held too.
    shared: bool,
}

impl Drop for EmbedClaim<'_> {
    fn drop(&mut self) {
        if self.shared {
            self.core.unclaim_shared(self.id);
        }
        self.core.embedding_now.lock().unwrap().remove(&self.id);
        self.core.embedded.notify_all();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.shadow = None; // ends the worker's receive loop
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.stop_follower();
        // a file shared with other processes: only the last of them to leave does what
        // follows, and nobody opens the file meanwhile (INIT)
        let leaving = self.last_to_leave();
        // (one that cannot tell, a process killed in the simulation, does nothing)
        let alone = if self.share.is_some() { leaving.as_ref().is_some_and(|(alone, _)| *alone) } else { true };
        // the log since the last checkpoint, and the last measurements, so the next open is
        // fast and starts calibrated; a database in memory has no next open, and a file opened
        // read-only is left as it is
        if alone && !self.poisoned.load(Atomic::SeqCst) && !self.store.in_memory() && self.store.writable() {
            // (shared: what the others committed since this process last looked is read first)
            if self.share.is_some() || self.store.wal_bytes_since_checkpoint() > 0 || self.unsaved_measurements() {
                if let Ok(_serial) = self.serial() {
                    if self.store.wal_bytes_since_checkpoint() > 0 || self.unsaved_measurements() {
                        let _ = self.checkpoint_locked();
                    }
                }
            }
            // what the log and the pages written over left free goes back to the file system,
            // from a session that wrote a checkpoint (for its commits, for a log it found, or
            // just above). One that only read leaves the file as it is, byte for byte, however
            // much of it is free: nothing is written to a file for having been looked at, and
            // an earlier version's file stays one that version opens. Its free pages go with
            // the next session that writes, or with VACUUM.
            // (shared: by any of the processes that had it open)
            if !self.keep_free_pages && (self.store.stats().checkpoints > 0 || self.cluster_wrote()) {
                // the log kept for replicas ends with the session
                self.end_retention();
                let s = self.store.stats();
                // free as well: the pages of the log's segment but one, which a compaction
                // leaves it (a megabyte once a megabyte has been written to the file, and
                // most of a file that holds little)
                let free = s.pages - s.used_pages.min(s.pages) + self.store.log_gain();
                if free >= CLOSE_FREE_MIN && free as f64 >= CLOSE_FREE_SHARE * s.pages as f64 {
                    let passes = if s.pages <= CLOSE_SMALL { 4 } else { 2 };
                    if let Ok(_serial) = self.serial() {
                        let _ = self.compact_locked(passes, Some(CLOSE_MOVE_MAX), false);
                    }
                }
            }
        }
        if let Some((alone, _init)) = leaving {
            self.left(alone);
        }
    }
}

/// Share of what the budget leaves after the resident structures that the page pool may take;
/// the rest is headroom for the allocator's own overhead and for query-time scratch (both
/// outside the counting allocator's view of live bytes; measured at 15-20% of the live heap
/// on Windows), so that the process stays within the budget, not just the engine's heap.
const POOL_SHARE: f64 = 0.875;

/// The file of a database shared with other processes, and the coordination with them.
type Shared = (Arc<dyn Io>, Arc<dyn Coord>);

/// A file another opener holds is busy, not broken.
fn file_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        Error::Busy(e.to_string())
    } else {
        e.into()
    }
}

fn pool_pages(budget: Option<usize>, resident: usize) -> usize {
    match budget {
        None => usize::MAX / PAGE,
        Some(b) => ((b.saturating_sub(resident) as f64 * POOL_SHARE) as usize).max(MIN_POOL) / PAGE,
    }
}

/// An open database: the engine (every method of `Core` is called through it) and the thread
/// that embeds the chunks waiting for an asynchronous model.
pub struct Database {
    core: Arc<Core>,
    embedding: Mutex<Option<JoinHandle<()>>>,
}

impl std::ops::Deref for Database {
    type Target = Core;

    fn deref(&self) -> &Core {
        &self.core
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        self.stop_background();
        self.core.stop_follower();
        // the engine closes (and checkpoints) when `core` is dropped after this
    }
}

impl Database {
    pub fn create(path: impl AsRef<Path>, schema: Schema) -> Result<Self> {
        Self::create_with(path, schema, Options::default())
    }

    pub fn create_with(path: impl AsRef<Path>, schema: Schema, options: Options) -> Result<Self> {
        let core = Core::create_with(path, schema, &options)?;
        Ok(Self::start(core, &options))
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::default())
    }

    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let core = Core::open_with(path, &options)?;
        Ok(Self::start(core, &options))
    }

    /// Stop the background embedding thread and wait for it (it finishes the batch it is
    /// in). Chunks still waiting stay as they are; `embed_pending` still works. A host whose
    /// models cannot be called late in its own shutdown calls this first.
    pub fn stop_background(&self) {
        {
            let (lock, cv) = &*self.core.signal;
            lock.lock().unwrap().1 = true;
            cv.notify_all();
        }
        let handle = self.embedding.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Stop the thread that keeps up with the other processes of the file, as if this one
    /// were suspended between two statements (it keeps the checkpoint it reads pinned, and
    /// its next statement still sees every commit), or start it again. For tests.
    #[doc(hidden)]
    pub fn set_following(&self, on: bool) {
        if on {
            Core::start_follower(&self.core);
        } else {
            self.core.stop_follower();
        }
    }

    /// Whether the background embedding thread is there.
    pub fn background_running(&self) -> bool {
        self.embedding.lock().unwrap().is_some()
    }

    fn start(core: Core, options: &Options) -> Self {
        let core = Arc::new(core);
        let embedding = (!options.manual_embedding && !options.read_only).then(|| {
            let (weak, signal) = (Arc::downgrade(&core), core.signal.clone());
            std::thread::Builder::new().name("qsql-embed".into()).spawn(move || embed_worker(weak, signal)).expect("spawn the embedding thread")
        });
        Core::start_follower(&core);
        // work a generation or an asynchronous index left unfinished when the file was closed
        core.wake();
        Database { core, embedding: Mutex::new(embedding) }
    }
}

/// Embed waiting chunks whenever a commit leaves some or a model is registered. After a
/// model failed for everything it was given, try again later with a growing pause.
fn embed_worker(core: Weak<Core>, signal: Signal) {
    let mut pause = Duration::ZERO;
    loop {
        {
            let (lock, cv) = &*signal;
            let mut g = lock.lock().unwrap();
            if pause.is_zero() {
                while !g.0 && !g.1 {
                    g = cv.wait(g).unwrap();
                }
            } else {
                g = cv.wait_timeout_while(g, pause, |s| !s.1).unwrap().0;
            }
            if g.1 {
                return;
            }
            g.0 = false;
        }
        loop {
            let Some(core) = core.upgrade() else { return };
            let step = core.embed_round(false);
            drop(core);
            if signal.0.lock().unwrap().1 {
                return;
            }
            let step = step.map(|(p, caught_up)| {
                if caught_up {
                    // what is written meanwhile goes to the model together, in one commit
                    let (lock, cv) = &*signal;
                    drop(cv.wait_timeout_while(lock.lock().unwrap(), GATHER, |s| !s.1).unwrap());
                }
                p
            });
            if signal.0.lock().unwrap().1 {
                return;
            }
            match step {
                Ok(p) if p.embedded + p.failed + p.filled > 0 => pause = Duration::ZERO,
                Ok(p) if p.outage => {
                    pause = (pause * 2).clamp(Duration::from_millis(250), Duration::from_secs(30));
                    break;
                }
                Ok(_) => {
                    pause = Duration::ZERO;
                    break;
                }
                // a storage failure: the database refuses work until it is reopened
                Err(_) => return,
            }
        }
    }
}

impl Core {
    fn assemble(path: PathBuf, store: Arc<Store>, mut state: State, options: &Options, share: Option<share::Share>) -> Self {
        if let Some(budget) = options.memory_budget {
            // a small share of the budget for the decoded runs of the terms queries use most
            state.set_warm_cap((budget / WARM_SHARE).max(1 << 20));
        }
        let analyzer = state.base().analyzer;
        let state = Arc::new(RwLock::new(state));
        let (tx, rx) = sync_channel(SHADOW_QUEUE);
        let worker = {
            let state = state.clone();
            std::thread::Builder::new().name("qsql-recall".into()).spawn(move || shadow_worker(state, rx)).expect("spawn the recall calibration thread")
        };
        Core {
            path,
            store,
            analyzer,
            state,
            shadow: Some(tx),
            worker: Some(worker),
            txn: Mutex::new(None),
            txn_over: Condvar::new(),
            txn_line: Mutex::new((0, VecDeque::new())),
            busy_timeout: std::sync::atomic::AtomicU64::new(options.busy_timeout.unwrap_or(BUSY_TIMEOUT).as_millis() as u64),
            id: DATABASES.fetch_add(1, Atomic::Relaxed),
            session: crate::sql::Session::new(true),
            parsed: Default::default(),
            functions: Default::default(),
            commit_lock: FairLock::new(),
            recent: Mutex::new(RecentDecisions::default()),
            memory_budget: options.memory_budget,
            checkpoint_bytes: options.checkpoint_bytes.unwrap_or(CHECKPOINT_BYTES),
            keep_free_pages: options.keep_free_pages,
            read_only: options.read_only,
            checkpoint_errors: Mutex::new(0),
            poisoned: AtomicBool::new(false),
            embedders: RwLock::new(options.embedders.iter().cloned().collect()),
            // the thread looks once for chunks left waiting by an earlier session
            signal: Arc::new((Mutex::new((true, false)), Condvar::new())),
            outages: Mutex::new(HashMap::new()),
            // random at every opening: from 0, a job that opens the file, calls embed_pending()
            // once and closes it probed the same places every time, and rejected texts sitting
            // there kept the rest of their batch waiting through every run
            probe_rounds: std::sync::atomic::AtomicU64::new(std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0u8)),
            unanswered: Mutex::new(HashMap::new()),
            pace: Mutex::new(HashMap::new()),
            query_vectors: Mutex::new(HashMap::new()),
            embedding_now: Mutex::new(HashSet::new()),
            embedded: Condvar::new(),
            layout: if options.layouts_before_e14 { Layout::BEFORE_E14 } else { Layout::E14 },
            share,
            idle: idle::Idle::new(),
        }
    }

    /// The file and the coordination with other processes, when the file is to be shared
    /// (see `Options.processes`): None opens it for this process alone.
    fn sharing(path: &Path, options: &Options, create: bool) -> Result<Option<Shared>> {
        if let Some(coord) = &options.coord {
            let io = options.io.clone().ok_or_else(|| Error::Invalid("a simulated machine needs its simulated file".into()))?;
            return Ok(Some((io, coord.clone())));
        }
        if options.io.is_some() || !options.processes.unwrap_or(share::SHARE_BY_DEFAULT) {
            return Ok(None);
        }
        let file = if create { FileIo::create_shared(path) } else { FileIo::open_shared(path) }.map_err(file_error)?;
        if file.remote() {
            // locks and shared memory do not reach the other machines that may open it
            return Ok(None);
        }
        let coord = OsCoord::open(path).map_err(file_error)?;
        Ok(Some((Arc::new(file), Arc::new(coord))))
    }

    fn create_with(path: impl AsRef<Path>, schema: Schema, options: &Options) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        validate_schema(&schema)?;
        if options.io.is_none() && options.coord.is_none() && path.exists() && std::fs::metadata(&path)?.len() > 0 {
            return Err(Error::Invalid(format!("{} already exists; open it instead", path.display())));
        }
        if let Some((io, coord)) = Self::sharing(&path, options, true)? {
            return Self::create_shared(path, schema, options, io, coord);
        }
        let io: Arc<dyn Io> = match &options.io {
            Some(io) => io.clone(),
            None => {
                if path.exists() && std::fs::metadata(&path)?.len() > 0 {
                    return Err(Error::Invalid(format!("{} already exists; open it instead", path.display())));
                }
                Arc::new(FileIo::create(&path).map_err(file_error)?)
            }
        };
        let store = Arc::new(Store::create(io, pool_pages(options.memory_budget, 0))?);
        store.set_log_retention(options.log_retain_bytes);
        let layout = if options.layouts_before_e14 { Layout::BEFORE_E14 } else { Layout::E14 };
        let state = State::new(schema, ANN_SEED, store.clone(), options.memory_budget.is_none(), layout)?;
        let db = Self::assemble(path, store, state, options, None);
        // the first checkpoint records the schema
        db.checkpoint()?;
        Ok(db)
    }

    /// `create_with` for a file other processes may open: they wait (INIT) until its first
    /// checkpoint is there.
    fn create_shared(path: PathBuf, schema: Schema, options: &Options, io: Arc<dyn Io>, coord: Arc<dyn Coord>) -> Result<Self> {
        let timeout = options.busy_timeout.unwrap_or(BUSY_TIMEOUT);
        let init = share::Init::take(&*coord, &path, timeout)?;
        if !coord.try_lock(crate::store::coord::PRESENT, crate::store::coord::Mode::Exclusive)? {
            return Err(Error::Busy(format!("{} is being opened by another process as it is made", path.display())));
        }
        let store = Arc::new(Store::create(io, pool_pages(options.memory_budget, 0))?);
        store.set_log_retention(options.log_retain_bytes);
        let layout = if options.layouts_before_e14 { Layout::BEFORE_E14 } else { Layout::E14 };
        let state = State::new(schema, ANN_SEED, store.clone(), options.memory_budget.is_none(), layout)?;
        let joined = share::Share::join(coord.clone(), &store, true, &path, options.log_retain_bytes, options.read_only)?;
        let db = Self::assemble(path, store, state, options, Some(joined));
        // the first checkpoint records the schema
        db.checkpoint()?;
        share::present_shared(&*coord)?;
        drop(init);
        Ok(db)
    }

    fn open_with(path: impl AsRef<Path>, options: &Options) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some((io, coord)) = Self::sharing(&path, options, false)? {
            return Self::open_shared(path, options, io, coord);
        }
        let io: Arc<dyn Io> = match &options.io {
            Some(io) => io.clone(),
            None => Arc::new(FileIo::open(&path).map_err(file_error)?),
        };
        let keep = options.memory_budget.is_none();
        let store = Arc::new(Store::open(io, pool_pages(options.memory_budget, 0))?);
        store.set_log_retention(options.log_retain_bytes);
        let snapshot = store.snapshot();
        if snapshot.is_none() {
            return Err(Error::Corrupt("snapshot".into(), "the file has no checkpoint".into()));
        }
        let layout = if options.layouts_before_e14 { Layout::BEFORE_E14 } else { Layout::E14 };
        let mut state = State::restore(State::decode_snapshot(&store.read_blob(snapshot)?)?, store.clone(), keep, layout)?;
        if state.csn != store.checkpoint_csn() {
            return Err(Error::Corrupt("snapshot".into(), format!("snapshot at csn {} but the checkpoint says {}", state.csn, store.checkpoint_csn())));
        }
        // the log after the checkpoint: the same operations, re-derived the same way
        store.wal_replay(|csn, payload| apply_logged(&mut state, csn, payload))?;
        let resident = state.resident_bytes();
        store.set_pool_budget(pool_pages(options.memory_budget, resident) * PAGE);
        Ok(Self::assemble(path, store, state, options, None))
    }

    /// `open_with` for a file other processes may have open (see `share`).
    fn open_shared(path: PathBuf, options: &Options, io: Arc<dyn Io>, coord: Arc<dyn Coord>) -> Result<Self> {
        use crate::store::coord::{Mode, PRESENT};
        let timeout = options.busy_timeout.unwrap_or(BUSY_TIMEOUT);
        let init = share::Init::take(&*coord, &path, timeout)?;
        let alone = coord.try_lock(PRESENT, Mode::Exclusive)?;
        let keep = options.memory_budget.is_none();
        let layout = if options.layouts_before_e14 { Layout::BEFORE_E14 } else { Layout::E14 };
        let store = Arc::new(Store::open(io, pool_pages(options.memory_budget, 0))?);
        store.set_log_retention(options.log_retain_bytes);
        let (state, joined) = if alone {
            // nobody else: the file is recovered as one process alone always did, and what
            // was replayed is made durable before anyone is told of it
            let snapshot = store.snapshot();
            if snapshot.is_none() {
                return Err(Error::Corrupt("snapshot".into(), "the file has no checkpoint".into()));
            }
            let mut state = State::restore(State::decode_snapshot(&store.read_blob(snapshot)?)?, store.clone(), keep, layout)?;
            if state.csn != store.checkpoint_csn() {
                return Err(Error::Corrupt("snapshot".into(), format!("snapshot at csn {} but the checkpoint says {}", state.csn, store.checkpoint_csn())));
            }
            let replayed = store.wal_replay(|csn, payload| apply_logged(&mut state, csn, payload))?;
            share::recovered(&store, replayed)?;
            let joined = share::Share::join(coord.clone(), &store, true, &path, options.log_retain_bytes, options.read_only)?;
            share::present_shared(&*coord)?;
            drop(init);
            (state, joined)
        } else {
            let joined = share::Share::join(coord.clone(), &store, false, &path, options.log_retain_bytes, options.read_only)?;
            let state = share::join_state(&store, &joined, init, keep, layout)?;
            (state, joined)
        };
        let resident = state.resident_bytes();
        store.set_pool_budget(pool_pages(options.memory_budget, resident) * PAGE);
        Ok(Self::assemble(path, store, state, options, Some(joined)))
    }

    /// A logged operation as its commit applied it. `fresh` holds the analyzers of the spaces
    /// created earlier in the same commit.
    fn replay_step(state: &State, fresh: &mut HashMap<u32, Analyzer>, op: LogOp) -> Result<Step> {
        let (space, op) = match op {
            LogOp::In(space, inner) => (space, *inner),
            other => (0, other),
        };
        let op = match op {
            LogOp::Table(t) => {
                if let TableOp::CreateRetrieval(def) | TableOp::CreateGeneration { def, .. } = &t {
                    fresh.insert(def.id, Analyzer::by_name(&def.analyzer)?);
                }
                return Ok(Step::Table(t));
            }
            LogOp::Put { doc_id, version, tenant, acl, attrs, chunks } => {
                let analyzer = match fresh.get(&space) {
                    Some(a) => *a,
                    None => state.space(space).map_err(|_| Error::Corrupt("log".into(), format!("a document for the unknown space {space}")))?.analyzer,
                };
                Op::Put(PreparedDoc { doc_id, version, tenant, acl, attrs, chunks: chunks.into_iter().map(|(ordinal, text, vector)| prepare_chunk(analyzer, ordinal, text, vector, NONE)).collect(), of_row: OfRow::Nothing })
            }
            LogOp::Row { space, doc_id, .. } => {
                return Err(Error::Corrupt("log".into(), format!("retrieval index {space}: the row {doc_id} before the changes of its commit")));
            }
            LogOp::Delete(d) => Op::Delete(d),
            LogOp::Grant(d, g) => Op::Grant(d, g),
            LogOp::Revoke(d, g) => Op::Revoke(d, g),
            LogOp::Members(p, g) => Op::Members(p, g),
            LogOp::FusionProfile(json) => Op::Profile(json),
            LogOp::Vectors(space, items) => return Ok(Step::Space(Box::new(SpaceOp { space, op: Op::Vectors(items) }))),
            LogOp::Failed(space, items, error) => return Ok(Step::Space(Box::new(SpaceOp { space, op: Op::Failed(items, error) }))),
            LogOp::Retry(space) => return Ok(Step::Space(Box::new(SpaceOp { space, op: Op::Retry }))),
            LogOp::Meta(space, doc_id, acl, attrs) => return Ok(Step::Space(Box::new(SpaceOp { space, op: Op::Meta { doc_id, acl, attrs } }))),
            LogOp::In(..) => return Err(Error::Corrupt("log".into(), "a space operation inside another".into())),
        };
        Ok(Step::Space(Box::new(SpaceOp { space, op })))
    }

    fn log_step(step: &Step) -> LogRef<'_> {
        let (space, op) = match step {
            Step::Table(t) => return LogRef::Table(t),
            Step::Space(o) => (o.space, &o.op),
        };
        let inner = match op {
            Op::Put(d) if d.of_row != OfRow::Nothing => {
                return LogRef::Row {
                    space,
                    doc_id: &d.doc_id,
                    version: d.version,
                    tenant: &d.tenant,
                    acl: &d.acl,
                    attrs: &d.attrs,
                    chunks: d.chunks.iter().filter_map(|c| c.at.map(|(from, len)| (from, len, if d.of_row == OfRow::TextsAndVector { &[][..] } else { &c.vector[..] }))).collect(),
                };
            }
            Op::Put(d) => LogRef::Put {
                doc_id: &d.doc_id,
                version: d.version,
                tenant: &d.tenant,
                acl: &d.acl,
                attrs: &d.attrs,
                chunks: d.chunks.iter().map(|c| (c.ordinal, c.text.as_str(), c.vector.as_slice())).collect(),
            },
            Op::Delete(d) => LogRef::Delete(d),
            Op::Grant(d, g) => LogRef::Grant(d, g),
            Op::Revoke(d, g) => LogRef::Revoke(d, g),
            Op::Profile(json) => LogRef::FusionProfile(json.as_deref()),
            Op::Members(p, g) => return LogRef::Members(p, g),
            Op::Vectors(items) => return LogRef::Vectors(space, items),
            Op::Failed(items, error) => return LogRef::Failed(space, items, error),
            Op::Retry => return LogRef::Retry(space),
            Op::Meta { doc_id, acl, attrs } => return LogRef::Meta(space, doc_id, acl, attrs),
        };
        if space == 0 {
            inner
        } else {
            LogRef::In(space, Box::new(inner))
        }
    }

    /// Whether the calling thread has a write transaction open (see `acting_as` for a host
    /// with sessions of its own).
    pub fn in_transaction(&self) -> bool {
        self.txn.lock().unwrap().as_ref().is_some_and(|t| t.owner == me())
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Committed log frames with a csn above `after`, oldest first, for a replica; None when
    /// the log that far back is no longer retained (the replica must re-bootstrap from a copy
    /// of the file). Retention is `Options.log_retain_bytes`, within this session; a file
    /// that is opened has the log since its last checkpoint, which is what it replayed.
    ///
    /// The frames lead from `after` to this database's latest commit, all of them: a replica
    /// that applies them is where the primary is. (Until 0.14.0 a primary that had been
    /// stopped and started again answered with no frame at all, also for the commits it made
    /// from then on, and its replicas stayed where they were without a word.)
    pub fn log_since(&self, after: u64) -> Result<Option<LogFrames>> {
        self.check_poison()?;
        self.fresh()?;
        // (no thread of this process moves the state or the log meanwhile)
        let _follow = self.checkpoint_guards();
        let _serial = self.commit_lock.lock();
        let csn = self.state.read().unwrap().csn;
        if after > csn {
            return Err(Error::Invalid(format!("the log after commit {after} was asked for, and this database is at commit {csn}: whoever asks has commits it did not get from here")));
        }
        Ok(self.store.wal_frames_from(after)?.filter(|frames| frames.last().map_or(after, |f| f.0) == csn))
    }

    /// Apply one log frame received from a primary: appended to this file's log (one sync)
    /// and applied exactly as the primary did. `csn` must be the next one.
    pub fn apply_log(&self, csn: u64, payload: &[u8]) -> Result<()> {
        self.check_poison()?;
        let _serial = self.serial()?;
        {
            let mut txn = self.txn.lock().unwrap();
            self.end_abandoned(&mut txn);
            if txn.is_some() {
                return Err(Error::TransactionActive);
            }
        }
        let current = self.state.read().unwrap().csn;
        if csn != current + 1 {
            return Err(Error::Invalid(format!("log frame {csn} does not follow {current}")));
        }
        // decoded and prepared before anything is written, so a bad frame leaves no trace
        let steps = prepare_logged(&self.state.read().unwrap(), csn, payload)?;
        let mut frame = Vec::with_capacity(WAL_FRAME_HEADER + payload.len());
        frame.resize(WAL_FRAME_HEADER, 0);
        frame.extend_from_slice(payload);
        self.append_and_apply(csn, frame, steps)?;
        self.maybe_checkpoint();
        Ok(())
    }

    fn check_poison(&self) -> Result<()> {
        if self.poisoned.load(Atomic::SeqCst) {
            return Err(Error::Storage("the in-memory state may not match the log after an earlier failure; reopen the database".into()));
        }
        Ok(())
    }

    /// Install a fusion profile (JSON with `bias`, `slope`, `pivot`, see `FusionProfile`) or,
    /// with None, remove it; either is one durable log write. Calibrated fusion needs one.
    pub fn set_fusion_profile(&self, json: Option<&str>) -> Result<()> {
        self.set_profile(0, json)
    }

    /// The same for the space of a retrieval index: a profile belongs to one embedding model.
    pub(crate) fn set_profile(&self, space: u32, json: Option<&str>) -> Result<()> {
        self.check_poison()?;
        if self.read_only {
            self.check_writable()?;
            return Err(Error::Invalid("this database is a read-only replica".into()));
        }
        json.map(FusionProfile::parse).transpose()?;
        if self.in_transaction() {
            return Err(Error::TransactionActive);
        }
        self.commit_direct(vec![Step::Space(Box::new(SpaceOp { space, op: Op::Profile(json.map(str::to_string)) }))]).map(|_| ())
    }

    /// The installed fusion profile, as written.
    pub fn fusion_profile(&self) -> Option<String> {
        let _ = self.fresh();
        self.state.read().unwrap().base().profile.as_ref().map(|(j, _)| j.clone())
    }

    /// Log and apply operations that are a commit of their own and touch nothing a
    /// transaction stages (a fusion profile, vectors that arrived for waiting chunks).
    fn commit_direct(&self, steps: Vec<Step>) -> Result<u64> {
        self.check_poison()?;
        let _serial = self.serial()?;
        self.commit_locked(steps)
    }

    /// `commit_direct` for a caller that holds the commit lock.
    fn commit_locked(&self, mut steps: Vec<Step>) -> Result<u64> {
        if steps.is_empty() {
            return Ok(self.state.read().unwrap().csn);
        }
        let csn = {
            let st = self.state.read().unwrap();
            plan(&st, &mut steps);
            st.csn + 1
        };
        let frame = encode_frame(&steps);
        self.append_and_apply(csn, frame, steps.into())?;
        self.maybe_checkpoint();
        Ok(csn)
    }

    // ---- embedding models ----

    /// Make an embedding model available under `name` in this process: retrieval indexes
    /// declared `EMBED WITH 'name'` embed their rows and their queries' texts with it.
    pub fn register_embedder(&self, name: &str, embedder: Arc<dyn Embedder>) {
        self.embedders.write().unwrap().insert(name.to_string(), embedder);
        self.query_vectors.lock().unwrap().clear();
        self.outages.lock().unwrap().clear();
        self.unanswered.lock().unwrap().clear();
        self.wake();
    }

    pub(crate) fn embedder(&self, name: &str) -> Option<Arc<dyn Embedder>> {
        self.embedders.read().unwrap().get(name).cloned()
    }

    pub(crate) fn wake(&self) {
        let (lock, cv) = &*self.signal;
        lock.lock().unwrap().0 = true;
        cv.notify_all();
    }

    /// The vector of a query text from a registered model; recent texts are remembered.
    ///
    /// The inner error is a call the model failed (it could not be reached, it refused, it
    /// rejected this text): that may pass, and a caller who left the channel to the engine
    /// is answered from the text alone meanwhile (see `Ctx::settle`). The outer error is
    /// what does not pass by itself: a model not registered here, or one whose answer
    /// cannot be used (another number of dimensions, NaN).
    ///
    /// A model that gave no answer at all (`EmbedError::unavailable`: not reached, too slow,
    /// rate limited) is left alone by queries for `QUERY_PAUSE`, twice as long each time it
    /// gives none again: they get the inner error at once, without the model being asked.
    /// Before that, every query during an outage asked the model and waited for its timeout,
    /// one after the other on a server. When the pause is over one query asks again, and
    /// while it waits the others still do not. Only that query's failure doubles the pause:
    /// queries that asked at the same moment and got no answer together are one outage (six
    /// threads asking at once took the pause straight to its maximum).
    pub(crate) fn embed_query(&self, model: &str, dim: usize, text: &str) -> Result<std::result::Result<Vec<f32>, String>> {
        let key = (model.to_string(), text.to_string());
        if let Some(v) = self.query_vectors.lock().unwrap().get(&key) {
            return Ok(Ok(v.clone()));
        }
        let e = self.embedder(model).ok_or_else(|| Error::Invalid(format!("the embedding model {model:?} is not registered in this process")))?;
        // whether this call asks a model again that queries were leaving alone
        let again = match self.unanswered.lock().unwrap().get_mut(model) {
            Some(u) if u.asking || Instant::now() < u.until => {
                return Ok(Err(format!("embedding model {model:?} gave no answer a moment ago and is not asked again yet: {}", u.error)));
            }
            Some(u) => {
                u.asking = true;
                true
            }
            None => false,
        };
        let asked = e.embed(std::slice::from_ref(&key.1), true);
        {
            let mut unanswered = self.unanswered.lock().unwrap();
            match &asked {
                Err(e) if e.unavailable => {
                    let now = Instant::now();
                    match unanswered.get_mut(model) {
                        Some(u) if again => {
                            u.pause = (u.pause * 2).min(QUERY_PAUSE_MAX);
                            u.until = now + u.pause;
                            u.asking = false;
                            u.error = e.message.clone();
                        }
                        // a query that asked at the same time has said so already
                        Some(u) => {
                            u.until = u.until.max(now + u.pause);
                            u.error = e.message.clone();
                        }
                        None => {
                            unanswered.insert(model.to_string(), Unanswered { error: e.message.clone(), pause: QUERY_PAUSE, until: now + QUERY_PAUSE, asking: false });
                        }
                    }
                }
                // an answer, be it a refusal of this text
                _ => {
                    unanswered.remove(model);
                }
            }
        }
        let out = match asked {
            Ok(out) => out,
            Err(e) => return Ok(Err(format!("embedding model {model:?} failed on the query text: {e}"))),
        };
        let v = retrieval::check_vectors(out, 1, dim).map_err(|e| Error::Invalid(format!("embedding model {model:?} failed on the query text: {e}")))?.pop().unwrap_or_default();
        let mut cache = self.query_vectors.lock().unwrap();
        if cache.len() >= QUERY_CACHE {
            cache.clear();
        }
        cache.insert(key, v.clone());
        Ok(Ok(v))
    }

    /// Embed the chunks that wait for a model registered in this process, batch after batch,
    /// until none of them can be embedded now. Each batch is one commit. The background
    /// thread does the same after every commit that leaves chunks waiting (unless the
    /// database was opened with `manual_embedding`).
    pub fn embed_pending(&self) -> Result<EmbedProgress> {
        let mut total = EmbedProgress::default();
        loop {
            let p = self.embed_step()?;
            total.embedded += p.embedded;
            total.failed += p.failed;
            total.filled += p.filled;
            total.waiting = p.waiting;
            total.outage = p.outage;
            if p.embedded + p.failed + p.filled == 0 {
                return Ok(total);
            }
        }
    }

    /// One step of the background work: a batch of rows into every generation being filled
    /// (`fill_step`), then one batch of embeddings per index.
    ///
    /// A chunk is marked as failed only on evidence that the model works: when the model
    /// embeds something else in the same round, another chunk or `CANARY`. When it fails for
    /// everything, the chunks keep waiting.
    pub fn embed_step(&self) -> Result<EmbedProgress> {
        self.embed_round(true).map(|(p, _)| p)
    }

    /// `embed_step`, and whether it caught up with the writers: it embedded something, less
    /// than a batch for every index, and nothing else is under way.
    ///
    /// The background thread then waits `GATHER` before its next step. Without that, beside
    /// writers that do not pause and with a model that answers within a millisecond it took
    /// the one or two chunks written since its last step, some 600 times a second: a call to
    /// the model and a commit each, and every one of those commits is a turn the writers
    /// wait for (`FairLock`; eight clients of the server wrote 7% fewer rows than when the
    /// background thread was simply overtaken). A model that takes 20 ms sets that pace by
    /// itself.
    ///
    /// Not while a generation is being built or waits for its switch: a switch embeds what
    /// is left itself only when that is little (`CATCH_UP`), so there the thread stays as
    /// close behind the writers as it can.
    ///
    /// `wait`: for a retrieval index another process embeds now, wait for its batch (the
    /// background thread leaves the index to it instead).
    fn embed_round(&self, wait: bool) -> Result<(EmbedProgress, bool)> {
        self.check_poison()?;
        self.fresh()?;
        let mut out = EmbedProgress::default();
        if self.read_only {
            return Ok((out, false));
        }
        out.filled = self.fill_step()?;
        let (defs, newer): (Vec<Arc<RetrievalDef>>, bool) = {
            let st = self.state.read().unwrap();
            let cat = &st.tables.catalog;
            // a generation after the serving one of its index
            let newer = cat.generations.values().any(|g| {
                let serving = g.members.iter().find(|m| m.id == g.serving).map_or(0, |m| m.number);
                g.members.iter().any(|m| m.number > serving)
            });
            (cat.retrievals.values().filter(|d| matches!(d.vectors, VectorSource::Model { .. })).cloned().collect(), newer)
        };
        let mut active = Vec::new();
        // every index got less than a batch: none has more waiting
        let mut partial = true;
        for def in defs {
            let before = out.embedded + out.failed;
            if self.embed_batch(&def, &mut out, wait)? {
                active.push(def.id);
            }
            partial &= out.embedded + out.failed - before < EMBED_BATCH;
        }
        let caught_up = partial && !newer && out.filled == 0 && !out.outage && out.embedded + out.failed > 0;
        let st = self.state.read().unwrap();
        for id in active {
            if let Ok(sp) = st.space(id) {
                let (without, failed) = sp.unembedded();
                out.waiting += without - failed;
            }
        }
        Ok((out, caught_up))
    }

    /// Claim retrieval index `id` for embedding, after the thread that holds it (if any) has
    /// committed its batch; where the file is shared, after the process that holds it has
    /// (with `wait`, for up to the busy timeout; without, the claim is not had then: None).
    fn claim_embedding(&self, id: u32, wait: bool) -> Result<Option<EmbedClaim<'_>>> {
        let mut now = self.embedding_now.lock().unwrap();
        while now.contains(&id) {
            now = self.embedded.wait(now).unwrap();
        }
        now.insert(id);
        drop(now);
        let mut claim = EmbedClaim { core: self, id, shared: false };
        if self.share.is_some() {
            if !self.claim_shared(id, wait)? {
                return Ok(None);
            }
            claim.shared = true;
            // the vectors of the process that had it are published by now
            self.fresh()?;
        }
        Ok(Some(claim))
    }

    /// One batch of embeddings for one index (one generation of it): up to `EMBED_BATCH`
    /// waiting chunks through its model, in one commit. False if the index's model is not
    /// registered in this process.
    ///
    /// One thread at a time per index: the background thread, `embed_pending()` and a
    /// switch's catch-up would otherwise read the same waiting chunks and each send them to
    /// the model (before this claim, calling `embed_pending()` while the background thread
    /// worked paid for every chunk twice). The one that comes second waits for the other's
    /// commit, then takes the chunks still waiting.
    ///
    /// When the model fails for the batch, is it the model or some of the texts?
    /// - No answer at all (`EmbedError::unavailable`: not reached, too slow, rate limited)
    ///   says it is the model, whatever the texts: nothing more is asked, everything waits.
    ///   The same from a text tried alone ends the round: that text and those after it wait
    ///   (marking them as failed is what a rate limit once did to texts the model would have
    ///   embedded a minute later).
    /// - Otherwise a few texts are tried alone. When the model embeds one of them it works,
    ///   and every text of the batch is tried: those it rejects are marked as failed.
    /// - When it embeds none of them, it is asked for `CANARY`. Embedded: the model works and
    ///   rejects these texts, so the rest of the batch is tried and what it rejects is marked
    ///   as failed, be that all of it. Not embedded: the model fails whatever it is sent
    ///   (down, a key it refuses, set up wrongly), nothing is marked and everything waits.
    ///
    /// Before the canary, texts tried alone that all failed were taken for an outage: a batch
    /// of which the model rejected nearly every text waited for a round whose few texts tried
    /// alone happened to hold a good one (minutes, with the pauses of the background thread),
    /// and rejected texts filling the head of the queue kept everything behind them waiting
    /// for good.
    fn embed_batch(&self, def: &Arc<RetrievalDef>, out: &mut EmbedProgress, wait: bool) -> Result<bool> {
        type Item = (String, i64, u32, String);
        let model = def.model.clone().unwrap_or_default();
        let Some(embedder) = self.embedder(&model) else { return Ok(false) };
        // another process embeds this index's chunks now: they are not sent twice
        let Some(_claim) = self.claim_embedding(def.id, wait)? else { return Ok(true) };
        let batch: Vec<Item> = {
            let st = self.state.read().unwrap();
            if st.space(def.id).is_err() {
                return Ok(true);
            }
            st.waiting(def.id, EMBED_BATCH)?
        };
        if batch.is_empty() {
            // nothing waits for the model: what it last failed for is no longer this index's
            // trouble (the message once stayed after the waiting rows had been deleted)
            let mut outages = self.outages.lock().unwrap();
            if outages.get(&def.id).is_some_and(|e| e.starts_with("embedding model")) {
                outages.remove(&def.id);
            }
            return Ok(true);
        }
        let started = Instant::now();
        let dim = def.dim as usize;
        let ask = |texts: &[String]| {
            self.paced(def.id, |p| {
                p.calls += 1;
                p.texts += texts.len() as u64;
                p.chars += texts.iter().map(|t| t.chars().count() as u64).sum::<u64>();
            });
            retrieval::embed_checked(&*embedder, dim, texts, false)
        };
        // `error`: the last refusal, which is what the texts marked as failed are told;
        // `silent`: the model gave no answer
        let (mut good, mut bad, mut error, mut silent) = (Vec::new(), Vec::new(), String::new(), String::new());
        // the model embedded the canary in this round
        let mut works = false;
        let texts: Vec<String> = batch.iter().map(|i| i.3.clone()).collect();
        match ask(&texts) {
            Ok(vs) => good.extend(batch.iter().zip(vs).map(|(i, v)| (i.0.clone(), i.1, i.2, v))),
            Err(e) if e.unavailable => silent = e.message,
            Err(e) => {
                error = e.message;
                let n = batch.len();
                // Text k alone. False when the model gave no answer: the round ends there.
                let alone = |k: usize, good: &mut Vec<(String, i64, u32, Vec<f32>)>, bad: &mut Vec<(String, i64, u32)>, error: &mut String, silent: &mut String| -> bool {
                    let i = &batch[k];
                    match ask(std::slice::from_ref(&i.3)) {
                        Ok(mut v) => good.push((i.0.clone(), i.1, i.2, v.pop().unwrap_or_default())),
                        Err(e) if e.unavailable => {
                            *silent = e.message;
                            return false;
                        }
                        Err(e) => {
                            bad.push((i.0.clone(), i.1, i.2));
                            *error = e.message;
                        }
                    }
                    true
                };
                // The texts tried first: m of them evenly spread, from a place that moves at
                // every round (a model that knows only some texts fails for the canary too,
                // and gets on only through a text tried alone: at fixed places, rejected texts
                // sitting exactly there kept the others waiting for good). A batch of one text
                // was that text alone already.
                let probes: BTreeSet<usize> = if n == 1 {
                    bad.push((batch[0].0.clone(), batch[0].1, batch[0].2));
                    BTreeSet::new()
                } else {
                    let m = ALONE_BEFORE_GIVING_UP.min(n);
                    let mut round = self.probe_rounds.fetch_add(1, Atomic::Relaxed);
                    let start = (crate::ann::splitmix(&mut round) % n as u64) as usize;
                    (0..m).map(|k| (start + k * n / m) % n).collect()
                };
                let mut answers = probes.iter().all(|&k| alone(k, &mut good, &mut bad, &mut error, &mut silent));
                if answers && good.is_empty() {
                    match ask(&[CANARY.to_string()]) {
                        Ok(_) => works = true,
                        Err(e) => {
                            answers = false;
                            if e.unavailable {
                                silent = e.message;
                            }
                        }
                    }
                }
                if answers {
                    let _ = (0..n).filter(|k| n > 1 && !probes.contains(k)).all(|k| alone(k, &mut good, &mut bad, &mut error, &mut silent));
                }
            }
        }
        if good.is_empty() && !works {
            out.outage = true;
            let why = if silent.is_empty() { error } else { silent };
            self.outages.lock().unwrap().insert(def.id, format!("embedding model {model:?}: {why}"));
            return Ok(true);
        }
        self.outages.lock().unwrap().remove(&def.id);
        out.embedded += good.len();
        out.failed += bad.len();
        let settled = (good.len() + bad.len()) as u64;
        let mut steps = Vec::new();
        if !good.is_empty() {
            steps.push(Step::Space(Box::new(SpaceOp { space: def.id, op: Op::Vectors(good) })));
        }
        if !bad.is_empty() {
            steps.push(Step::Space(Box::new(SpaceOp { space: def.id, op: Op::Failed(bad, format!("embedding model {model:?}: {error}")) })));
        }
        self.commit_direct(steps)?;
        self.paced(def.id, |p| {
            p.embed_secs += started.elapsed().as_secs_f64();
            p.embed_chunks += settled;
        });
        Ok(true)
    }

    /// Before a switch to the generation of `index` that is being built: embed the chunks of
    /// it that still wait, when they are few. Rows written while a generation is built reach
    /// it with the commit and get their vectors from the background a moment later, so with
    /// writes going on there are nearly always a few waiting, and a switch that insisted on
    /// none would have to be timed between two commits (it did until E13; the first run on
    /// Linux, where the background is a little slower to its commit, never found the moment).
    /// The caller holds the write transaction, so no row arrives meanwhile. More than
    /// `CATCH_UP` waiting chunks are left as they are: the switch then says how many wait.
    pub(crate) fn catch_up(&self, index: &str) -> Result<()> {
        let target = {
            let st = self.state.read().unwrap();
            let cat = &st.tables.catalog;
            let Some(serving) = cat.serving(index) else { return Ok(()) };
            let number = |id: u32| cat.place(id).map_or(1, |(_, g, _)| g.number);
            let cur = number(serving.id);
            cat.definitions(index).into_iter().find(|d| number(d.id) > cur && cat.place(d.id).is_some_and(|(_, g, _)| g.fill == Fill::Done))
        };
        let Some(def) = target else { return Ok(()) };
        if !matches!(def.vectors, VectorSource::Model { .. }) {
            return Ok(());
        }
        loop {
            let waiting = {
                let st = self.state.read().unwrap();
                match st.space(def.id) {
                    Ok(sp) => {
                        let (without, failed) = sp.unembedded();
                        without - failed
                    }
                    Err(_) => return Ok(()),
                }
            };
            if waiting == 0 || waiting > CATCH_UP {
                return Ok(());
            }
            let mut step = EmbedProgress::default();
            if !self.embed_batch(&def, &mut step, true)? || step.embedded + step.failed == 0 {
                // no model here, or it answers nothing now: the switch reports what waits
                return Ok(());
            }
        }
    }

    /// Change the pace record of generation `id`.
    fn paced(&self, id: u32, f: impl FnOnce(&mut Pace)) {
        f(self.pace.lock().unwrap().entry(id).or_default());
    }

    /// One batch of rows of the table into every generation that is still being filled: the
    /// rows after the generation's mark that are not in it yet (a row written since the
    /// generation was created is), in one commit that also moves the mark, so a crash loses
    /// neither. A row the index cannot take (a NULL in a FILTER column, say) stops the
    /// filling there and shows as the generation's error until the row is corrected. Returns
    /// the rows passed.
    fn fill_step(&self) -> Result<usize> {
        let filling: Vec<(Arc<RetrievalDef>, Option<Vec<u8>>, u64)> = {
            let st = self.state.read().unwrap();
            let cat = &st.tables.catalog;
            cat.generations
                .values()
                .flat_map(|g| g.members.iter())
                .filter_map(|m| match &m.fill {
                    Fill::After(k) => cat.retrieval_by_id(m.id).map(|d| (d.clone(), k.clone(), m.rows)),
                    Fill::Done => None,
                })
                .collect()
        };
        let mut passed = 0;
        for (def, after, rows) in filling {
            let _serial = self.serial()?;
            let started = Instant::now();
            let batch = {
                let st = self.state.read().unwrap();
                // dropped, or moved on, since the list was taken
                if !st.tables.catalog.place(def.id).is_some_and(|(_, g, _)| g.fill == Fill::After(after.clone())) {
                    continue;
                }
                let csn = st.csn + 1;
                Self::fill_batch(&st, &def, after.as_deref(), csn)
            };
            let (mut ops, n, last, done) = match batch {
                Ok(b) => b,
                Err(e) => {
                    self.outages.lock().unwrap().insert(def.id, format!("filling from the table stopped: {e}"));
                    continue;
                }
            };
            let mut analyzers = HashMap::new();
            analyzers.insert(def.id, Analyzer::by_name(&def.analyzer)?);
            analyze_all(puts(&mut ops, &analyzers));
            let mut steps: Vec<Step> = ops.into_iter().map(|o| Step::Space(Box::new(o))).collect();
            steps.push(Step::Table(TableOp::Filled { id: def.id, after: last.or(after), rows: rows + n, done }));
            self.commit_locked(steps)?;
            self.paced(def.id, |p| {
                p.fill_secs += started.elapsed().as_secs_f64();
                p.fill_rows += n;
            });
            let mut outages = self.outages.lock().unwrap();
            if outages.get(&def.id).is_some_and(|e| e.starts_with("filling")) {
                outages.remove(&def.id);
            }
            passed += n as usize;
        }
        Ok(passed)
    }

    /// The documents of the next rows of `def`'s table after `after` that the generation does
    /// not hold, as they are committed: (operations, rows passed, the last key passed, whether
    /// the table ended).
    #[allow(clippy::type_complexity)]
    fn fill_batch(st: &State, def: &RetrievalDef, after: Option<&[u8]>, csn: u64) -> Result<(Vec<SpaceOp>, u64, Option<Vec<u8>>, bool)> {
        let table = st.tables.catalog.by_id(def.table).cloned().ok_or_else(|| Error::Invalid(format!("retrieval index {}: its table is gone", def.name)))?;
        let sp = st.space(def.id)?;
        let view = View { base: &st.tables, overlay: None };
        let lo = match after {
            Some(k) => Bound::Excluded(k),
            None => Bound::Unbounded,
        };
        let (mut ops, mut n, mut last, mut bytes, mut full) = (Vec::new(), 0u64, None, 0usize, false);
        view.scan(table.id, lo, Bound::Unbounded, &mut |k, r| {
            let name = retrieval::doc_name(&table, k)?;
            if sp.doc_slots(&name)?.is_empty() {
                let row = table.decode(&r.full()?, usize::MAX)?;
                let doc = retrieval::row_doc(def, &table, k, &row)?;
                let of_row = of_row(def, &table, k, &doc);
                let own = doc.vector;
                let chunks = doc
                    .chunks
                    .into_iter()
                    .enumerate()
                    .map(|(i, place)| {
                        bytes += place.len();
                        // a model's vectors come afterwards, in the background
                        let vector = if matches!(def.vectors, VectorSource::Column(_)) { own.clone().unwrap_or_default() } else { Vec::new() };
                        chunk_of_row(i, &doc.text, place, of_row, vector)
                    })
                    .collect();
                ops.push(SpaceOp { space: def.id, op: Op::Put(PreparedDoc { doc_id: doc.name, version: csn as i64, tenant: doc.tenant, acl: doc.acl, attrs: doc.attrs, chunks, of_row }) });
            }
            n += 1;
            last = Some(k.to_vec());
            full = n >= FILL_ROWS || bytes >= FILL_BYTES;
            Ok(!full)
        })?;
        Ok((ops, n, last, !full))
    }

    /// The failed chunks of a retrieval index wait for an embedding again.
    pub(crate) fn retry_failed(&self, space: u32) -> Result<()> {
        if self.read_only {
            self.check_writable()?;
            return Err(Error::Invalid("this database is a read-only replica".into()));
        }
        self.commit_direct(vec![Step::Space(Box::new(SpaceOp { space, op: Op::Retry }))])?;
        self.outages.lock().unwrap().remove(&space);
        self.wake();
        Ok(())
    }

    /// The retrieval indexes over tables, with the state of their embeddings.
    pub fn retrieval_status(&self) -> Vec<RetrievalStatus> {
        let st = self.state.read().unwrap();
        let outages = self.outages.lock().unwrap();
        let pace = self.pace.lock().unwrap();
        let cat = &st.tables.catalog;
        let mut out = Vec::new();
        for name in cat.index_names() {
            let serving_number = cat.serving(&name).and_then(|d| cat.place(d.id)).map_or(1, |(_, g, _)| g.number);
            for def in cat.definitions(&name) {
                let Ok(sp) = st.space(def.id) else { continue };
                let Some((_, generation, serving)) = cat.place(def.id) else { continue };
                let (without, failed) = sp.unembedded();
                let model = matches!(def.vectors, VectorSource::Model { .. });
                let rows_total = st.tables.rows(def.table);
                let (filled, rows_done) = match generation.fill {
                    Fill::Done => (true, rows_total),
                    Fill::After(_) => (false, generation.rows.min(rows_total)),
                };
                let current = if sp.schema.dim == 0 { 0 } else { sp.chunks() as u64 - without };
                let pending = without - failed;
                let complete = filled && (!model || pending == 0);
                let role = match (serving, complete) {
                    (true, _) => "serving",
                    (false, false) => "building",
                    (false, true) if generation.number > serving_number => "ready",
                    (false, true) => "previous",
                };
                // what is left: rows to fill and, with a model, chunks to embed (those waiting
                // and those of the rows not filled yet), each at its own pace
                let p = pace.get(&def.id);
                let rows_left = (rows_total - rows_done) as f64;
                let chunks_left = if model { pending as f64 + rows_left * if rows_done > 0 { sp.chunks() as f64 / rows_done as f64 } else { 1.0 } } else { 0.0 };
                let at_pace = |left: f64, secs: f64, done: u64| if left == 0.0 { Some(0.0) } else if done > 0 { Some(left * secs / done as f64) } else { None };
                let eta_seconds = match (complete, p) {
                    (false, Some(p)) => match (at_pace(rows_left, p.fill_secs, p.fill_rows), at_pace(chunks_left, p.embed_secs, p.embed_chunks)) {
                        (Some(a), Some(b)) if a + b > 0.0 => Some(a + b),
                        _ => None,
                    },
                    _ => None,
                };
                out.push(RetrievalStatus {
                    name: name.clone(),
                    table: cat.by_id(def.table).map(|t| t.name.clone()).unwrap_or_default(),
                    documents: sp.docs(),
                    chunks: sp.chunks(),
                    terms: sp.terms(),
                    dim: sp.schema.dim,
                    analyzer: sp.schema.analyzer.clone(),
                    vectors: match def.vectors {
                        VectorSource::None => "none",
                        VectorSource::Column(_) => "column",
                        VectorSource::Model { asynchronous: false } => "model",
                        VectorSource::Model { asynchronous: true } => "model (async)",
                    },
                    model: def.model.clone(),
                    model_registered: def.model.as_ref().is_some_and(|m| self.embedders.read().unwrap().contains_key(m)),
                    current,
                    pending,
                    failed,
                    last_error: outages.get(&def.id).filter(|e| pending > 0 || !e.starts_with("embedding model")).cloned().or_else(|| sp.last_error.clone().filter(|_| failed > 0)),
                    fusion_profile: sp.profile.as_ref().and_then(|(j, _)| serde_json::from_str(j).ok()),
                    empty_token_chunks: sp.empty_token_chunks(),
                    generation: generation.number,
                    role,
                    rows_total,
                    rows_done,
                    eta_seconds,
                    model_calls: p.map_or(0, |p| p.calls),
                    model_texts: p.map_or(0, |p| p.texts),
                    model_chars: p.map_or(0, |p| p.chars),
                });
            }
        }
        out
    }

    /// Make every query-dependent choice of the query's fusion: the calibrated lexical weight
    /// comes from the profile and the cosine of the nearest dense candidate.
    fn resolve_fusion(&self, st: &Space, q: &Query, v: &[f32], dense: &[(u32, f64)]) -> Result<(Resolved, Option<f64>)> {
        let cosine = match dense.first() {
            Some(&(s, _)) => Some(st.cosine(v, s)?),
            None => None,
        };
        let fusion = q.fusion.clone().unwrap_or_default();
        let resolved = match fusion {
            Fusion::Rrf { k } => Resolved::Rrf { k },
            Fusion::Linear { lexical } => Resolved::Linear { lexical, name: "linear" },
            Fusion::Calibrated => {
                let (_, p) = st.profile.as_ref().ok_or_else(|| Error::Invalid("calibrated fusion needs a fusion profile; install one with set_fusion_profile or use linear or rrf".into()))?;
                Resolved::Linear { lexical: p.lexical_weight(cosine), name: "calibrated" }
            }
        };
        Ok((resolved, cosine))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schema(&self) -> Schema {
        let _ = self.fresh();
        self.state.read().unwrap().base().schema.clone()
    }

    pub fn analyzer(&self) -> Analyzer {
        self.analyzer
    }

    // ---- writes ----

    /// Take back the transaction if the thread it belongs to has ended (`Txn::abandoned`), and
    /// tell the threads that wait for it.
    fn end_abandoned(&self, txn: &mut Option<Txn>) {
        if txn.as_ref().is_some_and(Txn::abandoned) {
            *txn = None;
            self.txn_over.notify_all();
            self.txn_ended(txn);
        }
    }

    /// How long a writer waits for its turn.
    pub fn busy_timeout(&self) -> Duration {
        Duration::from_millis(self.busy_timeout.load(Atomic::Relaxed))
    }

    pub fn set_busy_timeout(&self, timeout: Duration) {
        self.busy_timeout.store(timeout.as_millis() as u64, Atomic::Relaxed);
    }

    /// The file's path, empty for a database in memory.
    pub fn file_name(&self) -> String {
        if self.in_memory() {
            return String::new();
        }
        self.path.to_string_lossy().into_owned()
    }

    /// Whether the database lives in memory only (`store::io::MemIo`).
    pub fn in_memory(&self) -> bool {
        self.store.in_memory()
    }

    pub fn begin(&self) -> Result<()> {
        let deadline = Instant::now() + self.busy_timeout();
        self.begin_here(deadline)?;
        // and, where the file is shared, the write transaction of the file
        self.begin_shared(deadline)
    }

    /// `begin` among the threads of this process.
    fn begin_here(&self, deadline: Instant) -> Result<()> {
        self.check_poison()?;
        crate::sql::not_inside(self)?;
        if self.read_only {
            // a file opened read-only says so; a replica says where its commits come from
            self.check_writable()?;
            return Err(Error::Invalid("this database is a read-only replica; commits arrive from its primary".into()));
        }
        let owner = me();
        // a transaction of this thread ends with the thread (one that is ending already has
        // ended); a host's own owner is not a thread
        let thread = ACTING.with(|a| a.get()).is_none().then(|| ALIVE.try_with(Arc::downgrade).unwrap_or_default());
        // one writer at a time, in the order they asked: wait for the transactions of the
        // threads before this one to end
        let timeout = self.busy_timeout();
        // this call's number in `txn_line`, once it has had to wait
        let mut place: Option<u64> = None;
        loop {
            // a commit under way is applied before the next transaction looks at the catalog
            let serial = self.commit_lock.lock();
            let mut txn = self.txn.lock().unwrap();
            self.end_abandoned(&mut txn);
            let mut line = self.txn_line.lock().unwrap();
            let first = match place {
                Some(p) => line.1.front() == Some(&p),
                None => line.1.is_empty(),
            };
            // this call gives up waiting: the one behind it may be first now, and must look
            let leave = |line: &mut (u64, VecDeque<u64>)| {
                if let Some(p) = place {
                    line.1.retain(|q| *q != p);
                    self.txn_over.notify_all();
                }
            };
            match txn.as_ref() {
                None if first => {
                    // those behind it are told when this transaction ends
                    if place.is_some() {
                        line.1.pop_front();
                    }
                    drop(line);
                    let catalog = self.state.read().unwrap().tables.catalog.clone();
                    *txn = Some(Txn { owner, thread, ops: Vec::new(), overlay: Overlay::new(catalog), savepoints: Vec::new(), by_savepoint: false });
                    return Ok(());
                }
                Some(t) if t.owner == owner => {
                    leave(&mut line);
                    return Err(Error::TransactionActive);
                }
                // held by another thread, or free and others have waited for it longer
                _ => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        leave(&mut line);
                        return Err(Error::Busy(format!("another thread has held the write transaction for {timeout:?}; this one gave up waiting")));
                    }
                    if place.is_none() {
                        let number = line.0;
                        line.0 = number + 1;
                        line.1.push_back(number);
                        place = Some(number);
                    }
                    drop(line);
                    // the holder needs the commit lock to finish
                    drop(serial);
                    // Woken when the transaction ends, or to look whether the thread holding
                    // it has: while that one lives and time is left there is nothing to do,
                    // and the commit lock is not asked for.
                    let mut txn = txn;
                    loop {
                        let left = deadline.saturating_duration_since(Instant::now());
                        let (t, waited) = self.txn_over.wait_timeout(txn, left.min(LOOK_FOR_ABANDONED)).unwrap();
                        txn = t;
                        let held = txn.as_ref().is_some_and(|t| !t.abandoned());
                        if !(waited.timed_out() && held && left > LOOK_FOR_ABANDONED) {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn stage(&self, op: Op) -> Result<()> {
        let owner = me();
        self.txn.lock().unwrap().as_mut().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?.ops.push(op);
        Ok(())
    }

    /// Run `f` in the open transaction, or in one of its own that commits when `f` succeeds:
    /// a writing statement outside BEGIN ... COMMIT commits by itself.
    pub(crate) fn autocommit<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.in_transaction() {
            return f();
        }
        self.begin()?;
        match f() {
            Ok(v) => {
                // the statement's own transaction: nobody could commit it again or take it back
                self.commit_or_rollback("the statement was not applied")?;
                Ok(v)
            }
            Err(e) => {
                // (INSERT OR FAIL: the rows before the one that failed stay)
                if self.txn.lock().unwrap().as_ref().is_some_and(|t| t.overlay.after == Some(OnFail::Fail)) {
                    self.commit_or_rollback("the statement was not applied")?;
                } else if self.in_transaction() {
                    let _ = self.rollback();
                }
                Err(e)
            }
        }
    }

    /// Commit, and take the transaction back if the commit fails with it left open (a model
    /// the commit needs failed; see `commit`). For whoever opened the transaction on behalf
    /// of a caller who cannot end it: a statement outside BEGIN ... COMMIT, a `with` block,
    /// a server request without a session. The error then ends with `now` (what became of
    /// the transaction) where a COMMIT's says that the transaction is still open: that was
    /// once said to callers who had no transaction, or none left.
    pub fn commit_or_rollback(&self, now: &str) -> Result<u64> {
        match self.commit() {
            Err(e) if self.in_transaction() => {
                let _ = self.rollback();
                Err(e.after_rollback(now))
            }
            other => other,
        }
    }

    /// Run one statement that changes tables: `f` reads the committed state and changes the
    /// transaction's overlay; if it fails, the statement's changes are taken back and the
    /// transaction stays open (unless the statement says otherwise: `Overlay::after`).
    /// `schema`: it may change the catalog.
    pub(crate) fn write_tables<T>(&self, schema: bool, f: impl FnOnce(&State, &mut Overlay) -> Result<T>) -> Result<T> {
        let (mut f, mut out) = (Some(f), None);
        self.write_each(schema, std::iter::once(()), |st, ov, ()| {
            let Some(f) = f.take() else { return Ok(()) };
            out = Some(f(st, ov)?);
            Ok(())
        })?;
        out.ok_or(Error::NoTransaction)
    }

    /// The same for a statement that runs once for each of `items`, up to the first run that
    /// fails: what the runs before it did stays. (Nobody else gets at the transaction or the
    /// committed state in between, so `items` are some hundred at a time.)
    pub(crate) fn write_each<I>(&self, schema: bool, items: impl Iterator<Item = I>, mut f: impl FnMut(&State, &mut Overlay, I) -> Result<()>) -> Result<()> {
        self.check_poison()?;
        self.fresh()?;
        let owner = me();
        let mut txn = self.txn.lock().unwrap();
        let t = txn.as_mut().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?;
        let mut out = Ok(());
        {
            let st = self.state.read().unwrap();
            for item in items {
                let mark = t.overlay.mark(schema);
                t.overlay.after = None;
                out = f(&st, &mut t.overlay, item);
                match t.overlay.after {
                    _ if out.is_ok() => continue,
                    Some(OnFail::Fail) => {}
                    _ => t.overlay.back_to(&mark),
                }
                break;
            }
        }
        if out.is_err() && t.overlay.after == Some(OnFail::Rollback) {
            *txn = None;
            self.txn_over.notify_all();
            self.txn_ended(&txn);
        }
        out
    }

    /// `SAVEPOINT name`: a place in the transaction to go back to. Outside a transaction it
    /// begins one, which the RELEASE of this savepoint commits.
    pub fn savepoint(&self, name: &str) -> Result<()> {
        let begun = !self.in_transaction();
        if begun {
            self.begin()?;
        }
        self.in_txn(|t| {
            t.by_savepoint |= begun;
            let mark = t.overlay.mark(true);
            t.savepoints.push((name.to_string(), mark, t.ops.len()));
            t.overlay.savepoints = t.savepoints.len();
            Ok(())
        })
    }

    /// `RELEASE name`: the savepoint is forgotten with those after it, and what was done since
    /// stays. Returns whether that was the end of a transaction that SAVEPOINT began.
    pub fn release(&self, name: &str) -> Result<bool> {
        let ends = self.in_txn(|t| {
            let at = t.place(name)?;
            if at == 0 && t.by_savepoint {
                return Ok(true);
            }
            t.savepoints.truncate(at);
            t.overlay.savepoints = at;
            Ok(false)
        })?;
        if ends {
            self.commit()?;
        }
        Ok(ends)
    }

    /// `ROLLBACK TO name`: what was done since the savepoint is taken back; it stays open.
    pub fn rollback_to(&self, name: &str) -> Result<()> {
        self.in_txn(|t| {
            let at = t.place(name)?;
            t.savepoints.truncate(at + 1);
            let (_, mark, ops) = &t.savepoints[at];
            t.overlay.back_to(mark);
            t.ops.truncate(*ops);
            t.overlay.savepoints = at + 1;
            Ok(())
        })
    }

    fn in_txn<T>(&self, f: impl FnOnce(&mut Txn) -> Result<T>) -> Result<T> {
        let owner = me();
        f(self.txn.lock().unwrap().as_mut().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?)
    }

    /// Run one reading statement over one consistent state; with `own`, through the open
    /// transaction's uncommitted table changes.
    pub(crate) fn read_tables<T>(&self, own: bool, f: impl FnOnce(&State, Option<&Overlay>) -> Result<T>) -> Result<T> {
        self.check_poison()?;
        self.fresh()?;
        self.idle.statement();
        let out = {
            // the caller's own open transaction is read through; without one the statement
            // reads the committed state and holds nothing that another reader needs (before
            // E13 every reading statement held the transaction slot, so they ran one at a time)
            let owner = me();
            let txn = if own { Some(self.txn.lock().unwrap()).filter(|t| t.as_ref().is_some_and(|t| t.owner == owner)) } else { None };
            let st = self.state.read().unwrap();
            f(&st, txn.as_ref().and_then(|t| t.as_ref()).map(|t| &t.overlay))
        };
        self.rebudget();
        out
    }

    pub fn put_document(&self, doc: DocumentInput) -> Result<()> {
        let prepared = self.prepare(doc)?;
        self.stage(Op::Put(prepared))
    }

    pub fn delete_document(&self, doc_id: &str) -> Result<()> {
        self.stage(Op::Delete(doc_id.to_string()))
    }

    pub fn grant(&self, doc_id: &str, group: &str) -> Result<()> {
        self.stage(Op::Grant(doc_id.to_string(), group.to_string()))
    }

    pub fn revoke(&self, doc_id: &str, group: &str) -> Result<()> {
        self.stage(Op::Revoke(doc_id.to_string(), group.to_string()))
    }

    pub fn set_membership(&self, principal: &str, groups: &[String]) -> Result<()> {
        self.stage(Op::Members(principal.to_string(), groups.to_vec()))
    }

    pub fn rollback(&self) -> Result<()> {
        crate::sql::not_inside(self)?;
        let owner = me();
        let mut txn = self.txn.lock().unwrap();
        if !txn.as_ref().is_some_and(|t| t.owner == owner) {
            return Err(Error::NoTransaction);
        }
        *txn = None;
        self.txn_over.notify_all();
        self.txn_ended(&txn);
        Ok(())
    }

    /// Append the transaction to the log (one sync), apply it, and checkpoint if due. The
    /// rows it changed in tables with retrieval indexes are first turned into those indexes'
    /// documents (see `derive`); if a model the commit needs fails, the transaction stays
    /// open.
    ///
    /// A transaction that changed nothing (it only read, or its statements found no row to
    /// change) is over without any of that: nothing is appended, no disk is waited for, and
    /// the number returned is that of the commit the database is at. (It used to be a frame
    /// of 25 bytes and a sync like any other, half a millisecond for `BEGIN; SELECT;
    /// COMMIT`, and a file that was only read in that way had been written to.)
    pub fn commit(&self) -> Result<u64> {
        self.check_poison()?;
        crate::sql::not_inside(self)?;
        let owner = me();
        if self.share.is_some() && self.txn.lock().unwrap().as_ref().is_some_and(|t| t.owner == owner && t.ops.is_empty() && t.overlay.is_empty()) {
            // a transaction that changed nothing asks no other process for anything
            let mut txn = self.txn.lock().unwrap();
            *txn = None;
            self.txn_over.notify_all();
            self.txn_ended(&txn);
            drop(txn);
            return Ok(self.state.read().unwrap().csn);
        }
        let _serial = self.serial()?;
        let mut guard = self.txn.lock().unwrap();
        let (derived, waiting) = {
            let _p = span(P::Derive);
            let t = guard.as_ref().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?;
            crate::sql::check_owed(&self.state.read().unwrap(), &t.overlay)?;
            self.derive(&t.overlay)?
        };
        let Txn { ops, overlay, .. } = guard.take().expect("checked above");
        drop(guard);
        // the next writer may begin: its commit waits for this one's (the commit lock)
        self.txn_over.notify_all();
        // the file's write transaction goes back once this commit is published, however
        // this ends
        let _txn_end = TxnEnd(self);
        let mut steps: Vec<Step> = ops.into_iter().map(|op| Step::Space(Box::new(SpaceOp { space: 0, op }))).collect();
        // what is temporary is not logged, and a transaction of nothing else is no commit
        let catalog = overlay.catalog.version();
        let (all, mut entries) = overlay.into_parts();
        let (temp, lasting): (Vec<TableOp>, Vec<TableOp>) = if all.iter().any(TableOp::is_temp) { all.into_iter().partition(TableOp::is_temp) } else { (Vec::new(), all) };
        if !temp.is_empty() {
            let mut state = self.state.write().unwrap();
            for op in &temp {
                if let Err(e) = state.tables.apply(op) {
                    self.poisoned.store(true, Atomic::SeqCst);
                    return Err(e);
                }
            }
        }
        steps.reserve(lasting.len());
        steps.extend(lasting.into_iter().map(Step::Table));
        if steps.is_empty() && derived.is_empty() {
            return Ok(self.state.read().unwrap().csn);
        }
        let csn = {
            let st = self.state.read().unwrap();
            let csn = st.csn + 1;
            // (the entries are those of the tables as the transaction knew them)
            if st.tables.catalog.version() != catalog {
                entries = Entries::default();
            }
            // a row's document carries the number of the commit that wrote it
            steps.extend(derived.into_iter().map(|mut o| {
                if let Op::Put(d) = &mut o.op {
                    d.version = csn as i64;
                }
                Step::Space(Box::new(o))
            }));
            plan(&st, &mut steps);
            csn
        };
        let frame = {
            let _p = span(P::LogEncode);
            encode_frame(&steps)
        };
        self.append_and_apply(csn, frame, Prepared { entries, ..steps.into() })?;
        if waiting {
            self.wake();
        }
        self.maybe_checkpoint();
        Ok(csn)
    }

    /// What a transaction's row changes mean for the retrieval indexes over their tables: per
    /// index, a document to put for every row written whose indexed columns changed (every
    /// row of the table, for an index the transaction creates) and one to delete for every
    /// row removed. A row of which only FILTER columns or the ACL column changed keeps its
    /// document: its attributes and groups are changed in place. A chunk whose text the committed document already holds keeps its vector;
    /// the others get theirs from the row's vector column, from the index's model right here
    /// (in batches, with no lock held), or later (an asynchronous model: the second value
    /// tells whether any chunk is left waiting).
    fn derive(&self, overlay: &Overlay) -> Result<(Vec<SpaceOp>, bool)> {
        if overlay.catalog.retrievals.is_empty() {
            return Ok((Vec::new(), false));
        }
        let mut ops: Vec<SpaceOp> = Vec::new();
        let mut analyzers: HashMap<u32, Analyzer> = HashMap::new();
        // per index: the chunks to embed here as (operation, chunk)
        let mut wants: Vec<(Arc<RetrievalDef>, Vec<(usize, usize)>)> = Vec::new();
        let mut waiting = false;
        {
            let st = self.state.read().unwrap();
            let view = View { base: &st.tables, overlay: Some(overlay) };
            let committed = View { base: &st.tables, overlay: None };
            let mut defs: Vec<&Arc<RetrievalDef>> = overlay.catalog.retrievals.values().collect();
            defs.sort_by_key(|d| d.id);
            for def in defs {
                let table = overlay.catalog.by_id(def.table).ok_or_else(|| Error::Invalid(format!("retrieval index {}: its table is gone", def.name)))?;
                analyzers.insert(def.id, Analyzer::by_name(&def.analyzer)?);
                // which generation of its index this is: only the one that answers has its
                // model asked inside the commit; the others never hold a write up
                let (serving, filling) = overlay.catalog.place(def.id).map_or((true, false), |(_, g, serving)| (serving, g.fill != Fill::Done));
                // None: the index is created by this transaction
                let space = st.space(def.id).ok();
                if space.is_none() && filling {
                    // a generation this transaction starts: filled in the background
                    continue;
                }
                let mut want: Vec<(usize, usize)> = Vec::new();
                let mut put = |key: &[u8], row: &[crate::value::Value], ops: &mut Vec<SpaceOp>| -> Result<()> {
                    let doc = {
                        let _p = span(P::RowDoc);
                        retrieval::row_doc(def, table, key, row)?
                    };
                    let old: HashMap<String, Option<Vec<f32>>> = match (space, def.vectors) {
                        (Some(_), VectorSource::Model { .. }) => st.doc_chunks(def.id, &doc.name)?.into_iter().collect(),
                        _ => HashMap::new(),
                    };
                    let of_row = of_row(def, table, key, &doc);
                    let mut chunks = Vec::with_capacity(doc.chunks.len());
                    for (i, place) in doc.chunks.into_iter().enumerate() {
                        let vector = match def.vectors {
                            VectorSource::None => Vec::new(),
                            VectorSource::Column(_) => doc.vector.clone().unwrap_or_default(),
                            VectorSource::Model { asynchronous } => match old.get(&doc.text[place.clone()]) {
                                Some(Some(v)) => v.clone(),
                                _ if asynchronous || !serving => {
                                    waiting = true;
                                    Vec::new()
                                }
                                _ => {
                                    want.push((ops.len(), i));
                                    Vec::new()
                                }
                            },
                        };
                        // analyzed below, every chunk of the commit together
                        chunks.push(chunk_of_row(i, &doc.text, place, of_row, vector));
                    }
                    ops.push(SpaceOp { space: def.id, op: Op::Put(PreparedDoc { doc_id: doc.name, version: 0, tenant: doc.tenant, acl: doc.acl, attrs: doc.attrs, chunks, of_row }) });
                    Ok(())
                };
                match space {
                    None => view.scan(table.id, Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
                        let row = table.decode(&r.full()?, usize::MAX)?;
                        put(k, &row, &mut ops)?;
                        Ok(true)
                    })?,
                    Some(_) => {
                        for (key, new) in overlay.changes(table.id) {
                            let old = committed.get(table.id, key)?;
                            match new {
                                Some(bytes) => {
                                    let row = table.decode(bytes, usize::MAX)?;
                                    if let Some(o) = &old {
                                        let before = table.decode(o, usize::MAX)?;
                                        let changed: Vec<u32> = (0..row.len() as u32).filter(|&c| def.reads(c) && !same(before.get(c as usize), row.get(c as usize))).collect();
                                        if changed.is_empty() {
                                            continue;
                                        }
                                        // the chunks do not depend on these columns
                                        if changed.iter().all(|c| (def.filters.contains(c) || def.acl == Some(*c)) && !def.text.contains(c) && def.tenant != Some(*c) && def.vectors != VectorSource::Column(*c)) {
                                            let doc = retrieval::row_doc(def, table, key, &row)?;
                                            ops.push(SpaceOp { space: def.id, op: Op::Meta { doc_id: doc.name, acl: doc.acl, attrs: doc.attrs } });
                                            continue;
                                        }
                                    }
                                    put(key, &row, &mut ops)?;
                                }
                                None => {
                                    if old.is_some() {
                                        ops.push(SpaceOp { space: def.id, op: Op::Delete(retrieval::doc_name(table, key)?) });
                                    }
                                }
                            }
                        }
                    }
                }
                if !want.is_empty() {
                    wants.push((def.clone(), want));
                }
            }
        }
        analyze_all(puts(&mut ops, &analyzers));
        for (def, want) in wants {
            let model = def.model.clone().unwrap_or_default();
            let embedder = self.embedder(&model).ok_or_else(|| {
                Error::Invalid(format!(
                    "retrieval index {}: the embedding model {model:?} is not registered in this process, so the rows cannot be embedded in their transaction (register it, or create the index with ASYNC); {STILL_OPEN}",
                    def.name
                ))
            })?;
            for batch in want.chunks(EMBED_BATCH) {
                let texts: Vec<String> = batch
                    .iter()
                    .map(|&(o, c)| match &ops[o].op {
                        Op::Put(d) => d.chunks[c].text.clone(),
                        _ => String::new(),
                    })
                    .collect();
                let vectors = retrieval::embed_checked(&*embedder, def.dim as usize, &texts, false)
                    .map_err(|e| Error::Invalid(format!("retrieval index {}: the embedding model {model:?} failed: {e}; {STILL_OPEN}", def.name)))?;
                for (&(o, c), v) in batch.iter().zip(vectors) {
                    if let Op::Put(d) = &mut ops[o].op {
                        d.chunks[c].vector = v;
                    }
                }
            }
        }
        Ok((ops, waiting))
    }

    fn checkpoint_due(&self) -> bool {
        if self.store.wal_bytes_since_checkpoint() >= self.checkpoint_bytes {
            return true;
        }
        match self.memory_budget {
            Some(b) => self.state.read().unwrap().dirty_bytes() as f64 > DIRTY_SHARE * b as f64,
            None => false,
        }
    }

    /// Checkpoint when due; a failure is counted, the commits stay durable in the log.
    fn maybe_checkpoint(&self) {
        if self.checkpoint_due() && self.checkpoint_locked().is_err() {
            *self.checkpoint_errors.lock().unwrap() += 1;
        }
    }

    /// Write the changed pages and blobs and a new superblock: the next open starts from here
    /// instead of replaying the log. Runs automatically after `checkpoint_bytes` of log, when
    /// the memory-only changes exceed a quarter of the budget, and on close.
    pub fn checkpoint(&self) -> Result<()> {
        self.check_poison()?;
        crate::sql::not_inside(self)?;
        self.check_writable()?;
        let _serial = self.serial()?;
        self.checkpoint_locked()
    }

    fn checkpoint_locked(&self) -> Result<()> {
        let _p = span(P::Checkpoint);
        let _guards = self.checkpoint_guards();
        self.before_checkpoint()?;
        let mut st = self.state.write().unwrap();
        let mut cp = self.store.checkpoint();
        let bytes = st.checkpoint(&mut cp)?;
        let released = {
            let _p = span(P::CpFinish);
            cp.finish(&bytes, st.csn)?
        };
        // no reader of this process holds a reference to the old pages: they take the
        // state's read lock (other processes' readers pin the checkpoint before)
        self.checkpoint_written(released)?;
        if self.memory_budget.is_some() {
            self.store.set_pool_budget(pool_pages(self.memory_budget, st.resident_bytes()) * PAGE);
        }
        Ok(())
    }

    /// Make the file as small as what it holds (SQL: `VACUUM`): what lies at its end is moved
    /// into the free pages before it, and the file is cut there. Pages become free when rows
    /// are deleted or written again, and when a checkpoint has passed the log; they are used
    /// again by later writes, and without this the file never gets smaller. Nothing changes
    /// for readers and writers except that they wait while it runs, as for a checkpoint; a
    /// crash at any point leaves the file as it was or as it was meant to be. Shared pages
    /// of which only a part has died are written again too (`Store::sparse_pages`), for
    /// which the file may get longer before it gets shorter.
    ///
    /// Returns the bytes the file lost by the call, as whoever looks at its length before
    /// and after finds them: 0 for a file that is as small as it gets, which is left as it
    /// is, and 0 as well for one that got longer, which happens when changes that were in
    /// the log only had to be written into pages first and no free ones took them.
    pub fn vacuum(&self) -> Result<u64> {
        self.check_poison()?;
        crate::sql::not_inside(self)?;
        self.check_writable()?;
        let _serial = self.serial()?;
        let before = self.store.file_len()?;
        // what a version before E14 wrote in the layouts it had is written as now, which
        // takes less room: in one checkpoint, so that the file holds each part either way
        let bring_up = self.state.write().unwrap().bring_up();
        // the values of columns that were dropped leave their rows
        let purged = self.state.write().unwrap().tables.purge()?;
        // and the vectors of rows that are gone do not keep pages that others could leave
        let packed = self.state.write().unwrap().pack_vectors()?;
        // what is in memory only goes to the file first; the pages it replaces become free
        if bring_up || purged || packed || self.store.wal_bytes_since_checkpoint() > 0 || self.unsaved_measurements() {
            if let Err(e) = self.checkpoint_locked() {
                if bring_up {
                    // a part of it is in memory as it would have been written: no later
                    // checkpoint may take that for what the file holds
                    self.poisoned.store(true, Atomic::SeqCst);
                }
                return Err(e);
            }
        }
        self.compact_locked(VACUUM_PASSES, None, true)?;
        // (shared: once the others have let go of the checkpoints before)
        self.cut_after_others(Instant::now() + self.busy_timeout())?;
        Ok(before.saturating_sub(self.store.file_len()?))
    }

    /// Write a copy of the database to `out`, as of its latest commit; returns the bytes
    /// written. The copy is a file of this format that opens like the original after a crash
    /// at this moment (its log is replayed). Commits and checkpoints wait while it is written;
    /// readers do not, and an open transaction stays open (its changes are not in the copy).
    /// Nothing is written to this database's own file.
    pub fn backup(&self, out: &mut dyn std::io::Write) -> Result<u64> {
        self.check_poison()?;
        crate::sql::not_inside(self)?;
        let _serial = self.serial()?;
        self.store.copy_to(out)
    }

    /// A file opened read-only refuses what would write it, before anything is tried: a
    /// write that failed would leave the database unusable until it is opened again.
    fn check_writable(&self) -> Result<()> {
        if self.store.writable() {
            return Ok(());
        }
        Err(Error::Invalid("attempt to write a readonly database: it was opened read-only".into()))
    }

    /// Whether a space holds measurements of its queries that no checkpoint has written.
    fn unsaved_measurements(&self) -> bool {
        self.state.read().map(|st| st.spaces().any(|(_, sp)| sp.calib.lock().map(|c| c.unsaved > 0).unwrap_or(false))).unwrap_or(false)
    }

    /// Checkpoints that move the end of the file down, until one finds nothing to move or
    /// next to nothing is free (a checkpoint cannot use the pages it frees itself, so the
    /// first can leave some for the second); at most `max_pages` moved in each. With
    /// `repack` the first also writes the small blobs of shared pages again in which much
    /// has died (`Store::sparse_pages`).
    ///
    /// Each of them is a checkpoint, with a snapshot and a directory written beside the ones
    /// before: where no free pages take those, the file would get longer by them. So none
    /// is made that has no room for them and nothing to gain: in a file without free pages,
    /// and after one that moved nothing (the next would write them beyond the end, the one
    /// after that back again, and the last of the passes would decide how the file is left).
    fn compact_locked(&self, passes: usize, max_pages: Option<u32>, repack: bool) -> Result<()> {
        let mut stuck = 0;
        let mut leave = false;
        let mut idle = false;
        for pass in 0..passes {
            let s = self.store.stats();
            let (pages, free) = (s.pages, s.pages - s.used_pages.min(s.pages));
            // shared pages in which blobs have died are written again, once
            let sparse = if repack && pass == 0 { self.store.sparse_pages() } else { SparsePages::default() };
            if !self.store.checkpoint_room() && (idle || (pass == 0 && free < CHECKPOINT_PAGES_MIN && sparse.is_empty())) {
                break;
            }
            // nothing lies where the file is to end, and the log is where it stays: the
            // checkpoint would move nothing, and write its snapshot and its directory
            if sparse.is_empty() && !self.store.compaction_due(stuck) {
                break;
            }
            let guards = self.checkpoint_guards();
            self.before_checkpoint()?;
            let mut st = self.state.write().unwrap();
            let mut cp = self.store.compaction(max_pages, stuck, leave, sparse);
            let bytes = st.checkpoint(&mut cp)?;
            let released = cp.finish(&bytes, st.csn)?;
            let (moved, was_stuck) = (released.moved(), stuck);
            stuck = released.stuck();
            self.checkpoint_written(released)?;
            drop(st);
            // (the log kept for replicas is read by other processes too, where they found it)
            if !self.others() {
                self.store.pack_kept_log()?;
            }
            self.store.truncate_tail()?;
            drop(guards);
            let s = self.store.stats();
            // nothing moved, nothing new that could, and the file as long as it was: that was
            // it. As the file closes, a megabyte of free pages is not worth another round,
            // unless it is a tenth of the file (the segment the log has just left, in a
            // file of a few megabytes)
            idle = moved == 0 && stuck == was_stuck;
            let free = s.pages - s.used_pages.min(s.pages);
            let little = max_pages.is_some() && free < CLOSE_FREE_MIN && (free as f64) < CLOSE_FREE_SHARE * s.pages as f64;
            if idle && stuck > 0 && !little {
                // the room made for what takes pages in a row did not come in one piece:
                // that stays where it is, and the line is where it was again
                (leave, stuck, idle) = (true, 0, false);
                continue;
            }
            if (idle && s.pages == pages) || little {
                break;
            }
        }
        // where none of them ran: a power loss between a compaction's checkpoint and the
        // cut that follows it leaves a file longer than its pages, and this is the cut
        self.store.truncate_tail()?;
        Ok(())
    }

    fn prepare(&self, doc: DocumentInput) -> Result<PreparedDoc> {
        let schema = self.schema();
        if doc.doc_id.is_empty() {
            return Err(Error::Invalid("doc_id must not be empty".into()));
        }
        if doc.doc_id.len() > crate::dict::MAX_KEY {
            return Err(Error::Invalid(format!("{}...: doc_id of {} bytes; the limit is {}", &doc.doc_id[..doc.doc_id.floor_char_boundary(32)], doc.doc_id.len(), crate::dict::MAX_KEY)));
        }
        let mut given: HashMap<String, AttrValue> = HashMap::new();
        for (name, value) in doc.attrs {
            if given.insert(name.clone(), value).is_some() {
                return Err(Error::Invalid(format!("attribute {name:?} given twice")));
            }
        }
        let mut attrs = Vec::with_capacity(schema.attrs.len());
        for (name, kind) in &schema.attrs {
            let v = given.remove(name).ok_or_else(|| Error::Invalid(format!("{}: missing attribute {name:?}", doc.doc_id)))?;
            let ok = matches!((kind, &v), (AttrType::Int, AttrValue::Int(_)) | (AttrType::Text, AttrValue::Text(_)));
            if !ok {
                return Err(Error::Invalid(format!("{}: attribute {name:?} must be {kind:?}", doc.doc_id)));
            }
            attrs.push(v);
        }
        if let Some(extra) = given.keys().next() {
            return Err(Error::Invalid(format!("{}: unknown attribute {extra:?}", doc.doc_id)));
        }
        let mut seen = BTreeSet::new();
        let mut chunks = Vec::with_capacity(doc.chunks.len());
        for c in doc.chunks {
            if !seen.insert(c.ordinal) {
                return Err(Error::Invalid(format!("{}: chunk ordinal {} given twice", doc.doc_id, c.ordinal)));
            }
            if c.vector.len() != schema.dim {
                return Err(Error::Invalid(format!("{}: vector has {} dimensions, the collection has {}", doc.doc_id, c.vector.len(), schema.dim)));
            }
            if c.vector.iter().any(|x| !x.is_finite()) {
                return Err(Error::Invalid(format!("{}: vector contains NaN or infinity", doc.doc_id)));
            }
            chunks.push(prepare_chunk(self.analyzer, c.ordinal, c.text, c.vector, NONE));
        }
        let acl: BTreeSet<String> = doc.acl.into_iter().collect();
        Ok(PreparedDoc { doc_id: doc.doc_id, version: doc.version, tenant: doc.tenant, acl: acl.into_iter().collect(), attrs, chunks, of_row: OfRow::Nothing })
    }

    // ---- reads ----

    fn check_query(q: &Query, dim: usize) -> Result<()> {
        if let Some(r) = q.approx {
            if !(r > 0.0 && r <= 1.0) {
                return Err(Error::Invalid(format!("approximate search needs a target recall in (0, 1], got {r}")));
            }
        }
        if matches!(q.channel, Channel::Dense | Channel::Hybrid) {
            if dim == 0 {
                return Err(Error::Invalid("this index holds no vectors: only lexical searches (mode => 'lexical') can be answered".into()));
            }
            let v = q.vector.as_deref().ok_or_else(|| Error::Invalid("dense and hybrid searches need a query vector".into()))?;
            if v.len() != dim {
                return Err(Error::Invalid(format!("query vector has {} dimensions, the collection has {dim}", v.len())));
            }
        }
        Ok(())
    }

    /// The dense answer under the exact-unless-asked contract. An approximate request is
    /// answered exactly when the cost model estimates the exact scan to be cheaper (a small
    /// eligible set, or one that is rare near the query), or when the scan finds the
    /// neighbours no closer than typical chunks.
    /// `pin` replays an earlier decision for the same request instead of deciding again.
    fn answer_dense(&self, st: &Space, q: &Query, v: &[f32], eligible: &Bitmap, pin: Option<Decision>) -> Result<DenseAnswer> {
        let live = st.chunks();
        let n = eligible.count();
        let mut plan = Plan {
            live,
            eligible: n,
            selectivity: n as f64 / live.max(1) as f64,
            target_recall: q.approx,
            estimated_recall: 1.0,
            ..Plan::default()
        };
        let mut estimates = String::new();
        let mut sample = None;
        let mut decision = None;
        let (method, reason) = match q.approx {
            None => ("exact", "default: approximation was not requested"),
            Some(r) if r >= 1.0 => ("exact", "target recall 1 asks for the exact answer"),
            Some(_) if q.k == 0 => ("exact", "k = 0"),
            Some(_) if pin == Some(None) => ("exact", "this request was answered exactly at this CSN before"),
            Some(target) => {
                let (patience, beta) = (patience(target, q.k), beta(target, q.k, n));
                // the cost model prices the scan as searches of this selectivity class have
                // measured it (k + patience at least); the search's kind, which needs the
                // planner's contrast, may then refine the scale
                let class = Bucket::of(target, q.k, n, live, 0.0).class();
                let reads = |c: &Choice| (q.k + scaled(patience, beta, c.scale).0).max(c.scanned.map_or(0, |f| (f * n as f64).ceil() as usize));
                let planned = st.calib.lock().unwrap().choose(class, target);
                let replay = pin.flatten();
                if replay.is_none() && planned.estimate.is_none() {
                    // measure before approximating: until background searches have measured how
                    // far searches of this selectivity class must scan, no stopping scale is
                    // trusted (on question embeddings the default reached a recall of 0.87, not
                    // 0.95). Nothing is planned: the answer is exact either way.
                    sample = Some((class, patience, beta));
                    decision = Some(None);
                    return self.answer_exact(st, q, eligible, plan, "exact", UNMEASURED, String::new(), sample, decision);
                }
                let mut sp = st.ann_plan(v, q.k, reads(&planned), eligible, n)?;
                // the kind of search, once the walk has judged its contrast
                let bucket = sp.pre_contrast.map_or(class, |c| Bucket::of(target, q.k, n, live, c));
                let mut choice = st.calib.lock().unwrap().choose(bucket, target);
                if let Some(scale) = replay {
                    choice.scale = scale;
                } else if bucket != class {
                    st.ann_reprice(&mut sp, q.k, reads(&choice), eligible)?;
                }
                decision = Some(None);
                plan.local_density = Some(sp.local_density);
                plan.ann_estimate_us = Some(sp.ann_ns / 1000.0);
                plan.exact_estimate_us = Some(sp.exact_ns / 1000.0);
                estimates = format!(" (estimated {:.0} µs approximate vs {:.0} µs exact)", sp.ann_ns / 1000.0, sp.exact_ns / 1000.0);
                if sp.prefers_ann() || replay.is_some() {
                    let (p, b) = scaled(patience, beta, choice.scale);
                    let r = st.dense_approx(v, q.k, p, b, &sp, eligible)?;
                    if r.flat {
                        plan.contrast = Some(r.contrast);
                        ("exact", "the nearest eligible chunks are hardly closer than typical ones, so the index cannot narrow the search")
                    } else {
                        return Ok(self.answer_ann(q, (patience, beta), choice, bucket, r, plan));
                    }
                } else if sp.looks_flat() {
                    plan.contrast = sp.pre_contrast;
                    ("exact", "the 1-bit codes of the nearest eligible chunks put them hardly closer than typical ones, so the index cannot narrow the search")
                } else {
                    sample = Some((bucket, patience, beta));
                    ("exact", "the cost model estimates the exact scan to be cheaper than an approximate one")
                }
            }
        };
        self.answer_exact(st, q, eligible, plan, method, reason, estimates, sample, decision)
    }

    #[allow(clippy::too_many_arguments)]
    fn answer_exact(
        &self,
        st: &Space,
        q: &Query,
        eligible: &Bitmap,
        mut plan: Plan,
        method: &'static str,
        reason: &'static str,
        estimates: String,
        sample: Option<(Bucket, usize, f64)>,
        decision: Option<Decision>,
    ) -> Result<DenseAnswer> {
        let n = eligible.count();
        let slots: Vec<u32> = eligible.ones().collect();
        let (hits, bounded, reranked) = st.dense_topk_traced(q.vector.as_deref().unwrap_or_default(), q.k, &slots)?;
        plan.method = method;
        plan.reason = reason;
        plan.threads = st.scan_threads(n);
        plan.bounded = bounded;
        plan.reranked = reranked;
        let threads = if plan.threads > 1 { format!(" on {} threads", plan.threads) } else { String::new() };
        let mut strategy = format!(
            "exact scan over {n} eligible chunks{threads}: int8 bounds for {bounded}, f32 distances for {reranked}; ACL and filter applied before top-k"
        );
        if q.approx.is_some() {
            strategy += &format!("; approximate search was requested, answered exactly because {reason}{estimates}");
        }
        Ok(DenseAnswer { hits, plan, strategy, ann: None, sample, decision })
    }

    /// `rule` is the unscaled (patience, β) of the search; `choice` the scale it ran at and the
    /// recall measured for its kind.
    fn answer_ann(&self, q: &Query, rule: (usize, f64), choice: Choice, bucket: Bucket, r: AnnResult, mut plan: Plan) -> DenseAnswer {
        let (patience, beta) = scaled(rule.0, rule.1, choice.scale);
        let (estimate, samples) = if r.complete || r.certified {
            (1.0, 0)
        } else {
            match choice.estimate {
                Some(e) => (e, choice.samples),
                None => (model(q.k, plan.eligible, r.eligible_scanned, r.last_contribution), 0),
            }
        };
        plan.method = "ann";
        plan.reason = "approximation was requested and the eligible set is large";
        plan.threads = 1;
        plan.estimated_recall = estimate;
        plan.calibration_samples = samples;
        plan.partitions = r.partitions;
        plan.probed = r.probed;
        plan.members_scanned = r.members_scanned;
        plan.eligible_scanned = r.eligible_scanned;
        plan.bounded = r.bounded;
        plan.reranked = r.reranked;
        plan.patience = patience;
        plan.stop_scale = Some(choice.scale);
        plan.contrast = Some(r.contrast);
        plan.geometric_recall = Some(r.geometric);
        plan.complete = r.complete;
        plan.certified = r.certified;
        let unit = if choice.pooled { "selectivity class" } else { "kind of search" };
        let scale = match choice.estimate {
            Some(_) => format!("stopping scale {} learned for this {unit}", choice.scale),
            None => format!("default stopping scale {} before measurements", choice.scale),
        };
        let ending = if r.complete {
            "every partition holding an eligible chunk was scanned".to_string()
        } else if r.certified {
            "no unscanned partition can hold a closer chunk".to_string()
        } else {
            format!(
                "stopped after {} eligible chunks without improving the top {} (patience {patience}; β {beta:.2} × the {} scanned before the last improvement; {scale})",
                r.eligible_scanned - r.last_contribution,
                q.k,
                r.last_contribution
            )
        };
        let basis = match (r.complete || r.certified, samples) {
            (true, _) => "complete scan".to_string(),
            (false, 0) => "scan model; this kind of search is not yet measured".to_string(),
            (false, n) => format!("measured at this scale by {n} background searches of this {unit}"),
        };
        let strategy = format!(
            "IVF-RaBitQ: scanned {} of {} partitions ({} eligible of {} chunks), {} int8 bounds, {} exact re-ranks; ACL and filter applied during the scan; {ending}; estimated recall {estimate:.3} ({basis}; geometric estimate {:.3})",
            r.probed, r.partitions, r.eligible_scanned, r.members_scanned, r.bounded, r.reranked, r.geometric
        );
        // a complete scan is measured too: its trajectory shows where a smaller scale stops
        DenseAnswer { hits: r.hits.clone(), plan, strategy, ann: Some(r), sample: Some((bucket, rule.0, rule.1)), decision: Some(Some(choice.scale)) }
    }

    /// The dense channel's answer, with the bookkeeping a search does: the decision is
    /// remembered for WHY NOT and a sampled request is sent to the background measurement.
    fn dense_channel(&self, st: &Space, q: &Query, eligible: &Bitmap, extra: Option<&Arc<Bitmap>>) -> Result<(Vec<(u32, f64)>, String, Plan)> {
        let v = q.vector.as_deref().unwrap_or_default();
        let ans = self.answer_dense(st, q, v, eligible, None)?;
        if let Some(d) = ans.decision {
            self.recent.lock().unwrap().put(fingerprint(st.id, q, extra), st.csn, d);
        }
        if let Some((bucket, patience, beta)) = ans.sample {
            if st.calib.lock().unwrap().should_sample(bucket) {
                self.send_shadow(st, ShadowJob {
                    space: st.id,
                    csn: st.csn,
                    bucket,
                    k: q.k,
                    vector: v.to_vec(),
                    principal: q.principal.clone(),
                    filter: q.filter.clone(),
                    extra: extra.cloned(),
                    patience,
                    beta,
                });
            }
        }
        Ok((ans.hits, ans.strategy, ans.plan))
    }

    /// The lexical channel's top `k` over `n` eligible chunks.
    fn lexical_channel(&self, st: &Space, q: &Query, eligible: &Bitmap, n: usize, k: usize) -> Result<(Vec<(u32, f64)>, String, Plan)> {
        let terms = Self::terms(st, q);
        let (ranked, lx) = st.lexical_topk(&terms, eligible, n, k)?;
        let scope = match st.schema.stats_scope {
            StatsScope::Tenant => "per-tenant",
            StatsScope::Global => "global",
        };
        let plan = Plan {
            method: "bm25",
            reason: lx.method,
            live: st.chunks(),
            eligible: n,
            selectivity: n as f64 / st.chunks().max(1) as f64,
            threads: 1,
            estimated_recall: 1.0,
            query_terms: terms.len(),
            matched_terms: lx.matched_terms,
            postings: lx.postings,
            candidates: lx.candidates,
            scored: lx.scored,
            postings_walked: lx.walked,
            lookups: lx.lookups,
            survivors: lx.survivors,
            score_bound: Some(lx.bound),
            ..Plan::default()
        };
        let strategy = format!(
            "BM25 with {scope} statistics over {n} eligible chunks; {} of {} query terms in the index ({}); {}: {} postings, {} chunks scored, {} abandoned early",
            lx.matched_terms,
            terms.len(),
            st.analyzer.name(),
            lx.method,
            lx.postings,
            lx.scored,
            lx.candidates - lx.scored
        );
        Ok((ranked, strategy, plan))
    }

    pub fn search(&self, q: &Query) -> Result<SearchOutcome> {
        self.fresh()?;
        let out = {
            let st = self.state.read().unwrap();
            self.search_in(st.base(), q, None)
        };
        self.rebudget();
        out
    }

    /// What the database may take of the memory, as it was opened.
    pub(crate) fn memory_budget(&self) -> Option<usize> {
        self.memory_budget
    }

    /// Size the page pool to what the budget leaves after the structures resident right now.
    pub(crate) fn rebudget(&self) {
        if let Some(b) = self.memory_budget {
            let resident = crate::alloc::live_bytes().saturating_sub(self.store.pool_bytes());
            self.store.set_pool_budget(pool_pages(Some(b), resident) * PAGE);
        }
    }

    /// A search over the given state; `extra` further restricts the eligible chunks (the
    /// verdict of a SQL join), like the filter, before any ranking.
    pub(crate) fn search_in(&self, st: &Space, q: &Query, extra: Option<&Arc<Bitmap>>) -> Result<SearchOutcome> {
        self.check_poison()?;
        Self::check_query(q, st.schema.dim)?;
        let eligible = st.eligible_with(q.principal.as_deref(), q.filter.as_ref(), extra.map(|x| &**x))?;
        let n = eligible.count();
        // the dense channel ranks vectors: a chunk still without one is found by its text only
        let with_vectors: Cow<'_, Bitmap> = if st.unembedded().0 == 0 { Cow::Borrowed(&eligible) } else { Cow::Owned(st.with_vectors(&eligible)) };
        let (ranked, strategy, plan): (Vec<(u32, f64, Option<Details>)>, String, Plan) = match q.channel {
            Channel::Dense => {
                let (hits, strategy, plan) = self.dense_channel(st, q, &with_vectors, extra)?;
                (hits.into_iter().map(|(s, d)| (s, d, None)).collect(), strategy, plan)
            }
            Channel::Lexical => {
                let (hits, strategy, plan) = self.lexical_channel(st, q, &eligible, n, q.k)?;
                (hits.into_iter().map(|(s, d)| (s, d, None)).collect(), strategy, plan)
            }
            Channel::Hybrid => {
                let window = q.window.unwrap_or(DEFAULT_WINDOW).max(q.k);
                let (lex, lstrategy, lplan) = self.lexical_channel(st, q, &eligible, n, window)?;
                let dq = Query { channel: Channel::Dense, k: window, ..q.clone() };
                let (den, dstrategy, dplan) = self.dense_channel(st, &dq, &with_vectors, extra)?;
                let (fusion, cosine) = self.resolve_fusion(st, q, dq.vector.as_deref().unwrap_or_default(), &den)?;
                let mut fused = fusion::fuse(&lex, &den, fusion, |s| st.chunk_id(s));
                fused.truncate(q.k);
                let rule = match fusion {
                    Resolved::Rrf { k } => format!("reciprocal rank fusion (k = {k})"),
                    Resolved::Linear { lexical, name: "calibrated" } => format!("calibrated linear fusion (lexical weight {lexical:.3} from the profile at dense top-1 cosine {:.3})", cosine.unwrap_or(0.0)),
                    Resolved::Linear { lexical, .. } => format!("linear fusion of min-max scores (lexical weight {lexical})"),
                };
                let strategy = format!(
                    "hybrid: {rule} over the top {window} of each channel ({} lexical, {} dense candidates); lexical: {lstrategy}; dense: {dstrategy}",
                    lex.len(),
                    den.len()
                );
                let plan = Plan {
                    method: "hybrid",
                    reason: fusion.name(),
                    live: st.chunks(),
                    eligible: n,
                    selectivity: n as f64 / st.chunks().max(1) as f64,
                    threads: dplan.threads,
                    target_recall: q.approx,
                    estimated_recall: dplan.estimated_recall,
                    calibration_samples: dplan.calibration_samples,
                    window,
                    lexical_weight: fusion.lexical_weight(),
                    dense_top1_cosine: cosine,
                    lexical: Some(Box::new(lplan)),
                    dense: Some(Box::new(dplan)),
                    ..Plan::default()
                };
                (fused.into_iter().map(|(s, f, d)| (s, f, Some(d))).collect(), strategy, plan)
            }
        };
        let hits: Vec<Hit> = ranked
            .into_iter()
            .map(|(s, score, details)| {
                let mut h = st.hit(s, score)?;
                h.details = details;
                Ok(h)
            })
            .collect::<Result<_>>()?;
        Ok(SearchOutcome { hits, strategy, eligible: plan.eligible, estimated_recall: plan.estimated_recall, plan })
    }

    /// The distinct analyzed terms of a query, sorted: the summation order of BM25 scores.
    fn terms(st: &Space, q: &Query) -> Vec<String> {
        let mut terms = st.analyzer.analyze(q.text.as_deref().unwrap_or(""));
        terms.sort();
        terms.dedup();
        terms
    }

    fn send_shadow(&self, st: &Space, job: ShadowJob) {
        let Some(tx) = &self.shadow else { return };
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = tx.try_send(job) {
            st.calib.lock().unwrap().dropped += 1;
        }
    }

    pub fn parse_filter(&self, json: &str) -> Result<Filter> {
        Filter::parse(json, &self.state.read().unwrap().base().schema)
    }

    /// The text of a live chunk, or None if there is no such chunk.
    pub fn chunk_text(&self, chunk_id: &str) -> Result<Option<String>> {
        self.fresh()?;
        let state = self.state.read().unwrap();
        let st = state.base();
        match st.slot_of(chunk_id)? {
            Some(s) => Ok(Some(st.text(s)?)),
            None => Ok(None),
        }
    }

    /// Everything stored for one channel: "base" the committed chunks, "lexical" the chunks
    /// whose every term has its posting and "dense" the members of the approximate index.
    pub fn scan(&self, channel: &str) -> Result<Vec<(String, String, i64)>> {
        self.check_poison()?;
        self.fresh()?;
        let state = self.state.read().unwrap();
        let st = state.base();
        match channel {
            "base" => st.base_rows(),
            "lexical" => st.lexical_indexed(),
            "dense" => st.dense_indexed(),
            _ => Err(Error::Invalid(format!("unknown scan channel {channel:?}"))),
        }
    }

    pub fn acl_pairs(&self) -> Result<Vec<(String, String)>> {
        self.fresh()?;
        self.state.read().unwrap().base().acl_pairs()
    }

    /// Verify the approximate index's invariants (every live chunk indexed exactly once, no
    /// dead member, consistent position maps).
    /// Where the bytes of the file are, as of the last checkpoint: one line per kind of data
    /// (megabytes, items), then how the file's pages are used.
    pub fn storage_report(&self) -> String {
        let _ = self.fresh();
        let st = self.state.read().unwrap();
        let mut out = String::new();
        let mut section = |title: String, rows: Result<Vec<(String, u64, u64)>>| match rows {
            Ok(rows) => {
                let total: u64 = rows.iter().map(|r| r.1).sum();
                out.push_str(&format!("{title}: {:.1} MB\n", total as f64 / 1048576.0));
                for (what, bytes, items) in rows {
                    let each = if items > 0 { format!("{items} items, {:.1} bytes each", bytes as f64 / items as f64) } else { String::new() };
                    out.push_str(&format!("  {what:<58} {:>9.1} MB  {each}\n", bytes as f64 / 1048576.0));
                }
            }
            Err(e) => out.push_str(&format!("{title}: {e}\n")),
        };
        section("tables".into(), st.tables.storage());
        for (id, sp) in st.spaces() {
            let name = st.tables.catalog.retrievals.values().find(|d| d.id == id).map_or("documents".to_string(), |d| format!("retrieval index {}", d.name));
            section(name, sp.storage());
        }
        let (pages, log, shared, live, whole) = self.store.usage();
        let mb = |pages: u64| pages as f64 * PAGE as f64 / 1048576.0;
        out.push_str(&format!(
            "file: {:.1} MB = log {:.1} + whole pages {:.1} + pages shared by small blobs {:.1} (live {:.1}, dead or padding {:.1}) + free {:.1}\n",
            mb(pages),
            mb(log),
            mb(whole),
            mb(shared),
            live as f64 / 1048576.0,
            mb(shared) - live as f64 / 1048576.0,
            mb(pages - log - shared - whole)
        ));
        out
    }

    pub fn check(&self) -> Result<()> {
        self.fresh()?;
        let st = self.state.read().unwrap();
        st.check_rows()?;
        for (id, sp) in st.spaces() {
            sp.check_ann().map_err(|e| Error::Corrupt(format!("the approximate index of space {id}"), e))?;
            sp.check_lexical().map_err(|e| Error::Corrupt(format!("the lexical index of space {id}"), e))?;
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        // (a statement that cannot follow says so itself; status reports what there is)
        let _ = self.fresh();
        let retrieval = self.retrieval_status();
        let state = self.state.read().unwrap();
        let st = state.base();
        let (indexed, largest) = st.ann.sizes();
        let calib = st.calib.lock().unwrap();
        let s: StoreStats = self.store.stats();
        Status {
            format: FORMAT,
            csn: state.csn,
            documents: st.docs(),
            chunks: st.chunks(),
            terms: st.terms(),
            dim: st.schema.dim,
            analyzer: st.schema.analyzer.clone(),
            stats_scope: st.schema.stats_scope,
            empty_token_chunks: st.empty_token_chunks(),
            int8_mean_err: st.int8_mean_err(),
            ann: AnnStatus {
                partitions: st.ann.partitions(),
                indexed,
                largest_partition: largest,
                maintenance: st.ann.stats,
                calibration_samples: calib.samples,
                shadow_dropped: calib.dropped,
            },
            storage: StorageStatus {
                pages: s.pages,
                used_pages: s.used_pages,
                pool_pages: s.pool_pages,
                pool_budget_pages: s.pool_budget_pages,
                pool_hits: s.pool_hits,
                pool_misses: s.pool_misses,
                checkpoints: s.checkpoints,
                checkpoint_seq: s.checkpoint_seq,
                wal_bytes_since_checkpoint: s.wal_bytes_since_checkpoint,
                resident_bytes: state.resident_bytes(),
                estimated_resident_bytes: state.estimated_resident_bytes(),
                dirty_bytes: state.dirty_bytes(),
                memory_budget: self.memory_budget,
                checkpoint_errors: *self.checkpoint_errors.lock().unwrap(),
                older_layouts: state.older_layouts(),
            },
            fusion_profile: st.profile.as_ref().and_then(|(j, _)| serde_json::from_str(j).ok()),
            retrieval,
        }
    }

    /// Why `chunk_id` is not in the answer to `q` (spec AT-3): the first pipeline stage that
    /// excludes it, or RETURNED with its rank. A chunk the principal cannot see gets exactly the
    /// same answer as one that does not exist, so the call cannot probe for hidden documents.
    /// For an approximate dense query, a chunk the exact answer would return but the
    /// approximate one does not is an ANN_MISS. For a hybrid query the answer names each
    /// channel's verdict (in the window, WINDOW, ANALYZER or ANN_MISS), NO_CHANNEL when no
    /// channel produced the chunk, and otherwise its fused rank with the score's composition.
    pub fn why_not(&self, q: &Query, chunk_id: &str) -> Result<WhyNot> {
        self.fresh()?;
        let st = self.state.read().unwrap();
        self.why_not_in(st.base(), q, chunk_id, None)
    }

    /// `why_not` over the given state, with a join's restriction of the eligible chunks.
    pub(crate) fn why_not_in(&self, st: &Space, q: &Query, chunk_id: &str, extra: Option<&Arc<Bitmap>>) -> Result<WhyNot> {
        self.check_poison()?;
        Self::check_query(q, st.schema.dim)?;
        let answer = |stage: &'static str, detail: Option<serde_json::Value>| WhyNot { stage, detail, csn: st.csn, explain_version: 3 };
        let Some(slot) = st.slot_of(chunk_id)? else { return Ok(answer("NOT_VISIBLE", None)) };
        if let Some(p) = &q.principal {
            if !st.visible(p, &st.slot_doc(slot)?)? {
                return Ok(answer("NOT_VISIBLE", None));
            }
        }
        if let Some(f) = &q.filter {
            let (attrs, tenant) = st.slot_attrs(slot)?;
            if let Some(pred) = f.first_failure(&attrs, &tenant, &st.schema) {
                return Ok(answer("FILTER", Some(serde_json::json!({ "predicate": pred }))));
            }
        }
        if extra.is_some_and(|x| !x.get(slot as usize)) {
            return Ok(answer("FILTER", Some(serde_json::json!({ "predicate": "the joined tables or the id condition exclude this chunk" }))));
        }
        let eligible = st.eligible_with(q.principal.as_deref(), q.filter.as_ref(), extra.map(|x| &**x))?;
        let n = eligible.count();
        let (rank, score, kth) = match q.channel {
            Channel::Lexical => {
                let terms = Self::terms(st, q);
                let Some((rank, score)) = st.lexical_rank(&terms, &eligible, slot)? else {
                    return Ok(answer("ANALYZER", Some(serde_json::json!({ "query_terms": terms, "analyzer": st.analyzer.name() }))));
                };
                let kth = st.lexical_topk(&terms, &eligible, n, q.k)?.0.last().map(|r| r.1);
                (rank, Some(score), kth)
            }
            Channel::Dense => {
                if !st.has_vector(slot) {
                    return Ok(answer("NO_VECTOR", Some(serde_json::json!({ "reason": "the chunk has no vector (its embedding is pending or failed); it is found by its text only" }))));
                }
                let with_vectors = st.with_vectors(&eligible);
                let slots: Vec<u32> = with_vectors.ones().collect();
                let ranked = st.dense_ranked(q.vector.as_deref().unwrap_or_default(), &slots)?;
                let rank = ranked.iter().position(|(s, _)| *s == slot).map(|i| i + 1).unwrap_or(usize::MAX);
                let score = ranked.get(rank.wrapping_sub(1)).map(|r| r.1);
                if q.approx.is_some() {
                    // how the caller's answer was found, if this request was answered at this CSN
                    let pin = self.recent.lock().unwrap().get(fingerprint(st.id, q, extra), st.csn);
                    let ans = self.answer_dense(st, q, q.vector.as_deref().unwrap_or_default(), &with_vectors, pin)?;
                    if let Some(r) = &ans.ann {
                        if let Some(pos) = r.hits.iter().position(|h| h.0 == slot) {
                            return Ok(answer("RETURNED", Some(serde_json::json!({ "rank": pos + 1, "score": score, "method": "ann" }))));
                        }
                        if rank <= q.k {
                            return Ok(answer("ANN_MISS", Some(Self::ann_miss(st, r, slot, rank, score))));
                        }
                    }
                }
                (rank, score, ranked.get(q.k.wrapping_sub(1)).map(|r| r.1))
            }
            Channel::Hybrid => return self.why_not_hybrid(st, q, &eligible, n, slot, extra, answer),
        };
        if rank <= q.k {
            return Ok(answer("RETURNED", Some(serde_json::json!({ "rank": rank, "score": score }))));
        }
        Ok(answer("CUTOFF", Some(serde_json::json!({ "rank": rank, "score": score, "k": q.k, "kth_score": kth }))))
    }

    fn ann_miss(st: &Space, r: &AnnResult, slot: u32, exact_rank: usize, score: Option<f64>) -> serde_json::Value {
        let part = st.ann.part_of(slot);
        serde_json::json!({
            "exact_rank": exact_rank,
            "score": score,
            "partition_scanned": r.probe_rank.contains_key(&part),
            "partitions_scanned": r.probed,
            "partitions": r.partitions,
            "eligible_scanned": r.eligible_scanned,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn why_not_hybrid(&self, st: &Space, q: &Query, eligible: &Bitmap, n: usize, slot: u32, extra: Option<&Arc<Bitmap>>, answer: impl Fn(&'static str, Option<serde_json::Value>) -> WhyNot) -> Result<WhyNot> {
        let window = q.window.unwrap_or(DEFAULT_WINDOW).max(q.k);
        let terms = Self::terms(st, q);
        let (lex, _) = st.lexical_topk(&terms, eligible, n, window)?;
        let lex_rank = lex.iter().position(|(s, _)| *s == slot).map(|i| i + 1);
        let lexical = match lex_rank {
            Some(rank) => serde_json::json!({ "stage": "CANDIDATE", "rank": rank }),
            None => match st.lexical_rank(&terms, eligible, slot)? {
                None => serde_json::json!({ "stage": "ANALYZER", "query_terms": terms, "analyzer": st.analyzer.name() }),
                Some((rank, score)) => serde_json::json!({ "stage": "WINDOW", "rank": rank, "score": score, "window": window }),
            },
        };
        let dq = Query { channel: Channel::Dense, k: window, ..q.clone() };
        let v = dq.vector.as_deref().unwrap_or_default();
        let pin = self.recent.lock().unwrap().get(fingerprint(st.id, &dq, extra), st.csn);
        let with_vectors = st.with_vectors(eligible);
        let ans = self.answer_dense(st, &dq, v, &with_vectors, pin)?;
        let den_rank = ans.hits.iter().position(|(s, _)| *s == slot).map(|i| i + 1);
        let dense = match den_rank {
            Some(rank) => serde_json::json!({ "stage": "CANDIDATE", "rank": rank, "method": ans.plan.method }),
            None if !st.has_vector(slot) => serde_json::json!({ "stage": "NO_VECTOR" }),
            None => {
                let slots: Vec<u32> = with_vectors.ones().collect();
                let ranked = st.dense_ranked(v, &slots)?;
                let rank = ranked.iter().position(|(s, _)| *s == slot).map(|i| i + 1).unwrap_or(usize::MAX);
                let score = ranked.get(rank.wrapping_sub(1)).map(|r| r.1);
                match &ans.ann {
                    Some(r) if rank <= window => {
                        let mut d = Self::ann_miss(st, r, slot, rank, score);
                        d["stage"] = "ANN_MISS".into();
                        d["window"] = window.into();
                        d
                    }
                    _ => serde_json::json!({ "stage": "WINDOW", "rank": rank, "score": score, "window": window, "method": ans.plan.method }),
                }
            }
        };
        let channels = serde_json::json!({ "lexical": lexical, "dense": dense });
        if lex_rank.is_none() && den_rank.is_none() {
            return Ok(answer("NO_CHANNEL", Some(serde_json::json!({ "window": window, "channels": channels }))));
        }
        let (fusion, _) = self.resolve_fusion(st, q, v, &ans.hits)?;
        let fused = fusion::fuse(&lex, &ans.hits, fusion, |s| st.chunk_id(s));
        let pos = fused.iter().position(|r| r.0 == slot).expect("a channel candidate is in the fused list");
        let details = serde_json::to_value(&fused[pos].2).unwrap_or_default();
        if pos < q.k {
            return Ok(answer("RETURNED", Some(serde_json::json!({ "rank": pos + 1, "score": fused[pos].1, "details": details, "channels": channels }))));
        }
        let kth = fused.get(q.k.wrapping_sub(1)).map(|r| r.1);
        Ok(answer(
            "CUTOFF",
            Some(serde_json::json!({ "rank": pos + 1, "score": fused[pos].1, "k": q.k, "kth_score": kth, "details": details, "channels": channels })),
        ))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WhyNot {
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
    pub csn: u64,
    pub explain_version: u32,
}

/// Apply one committed log frame to the state: the same operations in the same order as the
/// commit that wrote it.
fn apply_logged(state: &mut State, csn: u64, payload: &[u8]) -> Result<()> {
    let steps = prepare_logged(state, csn, payload)?;
    apply_steps(state, steps, csn)
}

/// The operations of a logged commit, decoded, analyzed and planned, ready to apply to the
/// state they were prepared from.
fn prepare_logged(state: &State, csn: u64, payload: &[u8]) -> Result<Prepared> {
    if csn != state.csn + 1 {
        return Err(Error::Corrupt("log".into(), format!("commit {csn} follows {}", state.csn)));
    }
    let mut logged: Vec<LogOp> = decode("log frame", payload)?;
    // the documents of rows follow the changes of the tables, and are made from them
    let mut rows = logged.split_off(logged.iter().position(|op| matches!(op, LogOp::Row { .. })).unwrap_or(logged.len()));
    let mut of_rows = Vec::new();
    if !rows.is_empty() && logged.iter().all(|op| !matches!(op, LogOp::Table(t) if !matches!(t, TableOp::Put { .. } | TableOp::Delete { .. } | TableOp::Filled { .. } | TableOp::NextRow { .. }))) {
        let written = logged.iter().filter_map(|op| match op {
            LogOp::Table(TableOp::Put { table, key, row }) => Some(((*table, &key[..]), &row[..])),
            _ => None,
        });
        of_rows = documents_of_rows(state, std::mem::take(&mut rows), &written.collect())?;
    }
    let mut fresh = HashMap::new();
    let mut steps = Vec::with_capacity(logged.len() + of_rows.len());
    for op in logged {
        steps.push(Core::replay_step(state, &mut fresh, op)?);
    }
    steps.extend(of_rows);
    Ok(Prepared { steps: planned(state, steps)?, rows, entries: Entries::default() })
}

/// The steps with the partitions of their chunks chosen.
fn planned(state: &State, mut steps: Vec<Step>) -> Result<Vec<Step>> {
    plan(state, &mut steps);
    Ok(steps)
}

/// The operations of a commit from the first document the log tells of as a row
/// (`LogOp::Row`) on. Such a document is made from its row: from `written`, those the commit
/// itself wrote (by table and key), or the state's.
fn documents_of_rows(state: &State, rows: Vec<LogOp>, written: &HashMap<(u32, &[u8]), &[u8]>) -> Result<Vec<Step>> {
    let mut steps = Vec::with_capacity(rows.len());
    let mut fresh = HashMap::new();
    for op in rows {
        let LogOp::Row { space, doc_id, version, tenant, acl, attrs, chunks } = op else {
            steps.push(Core::replay_step(state, &mut fresh, op)?);
            continue;
        };
        let (text, vector) = state.row_parts(space, &doc_id, written)?;
        let chunks = chunks.into_iter().enumerate().map(|(i, (from, len, own))| {
            let piece = text.get(from as usize..from as usize + len as usize).ok_or_else(|| Error::Corrupt("log".into(), format!("chunk {i} of the row {doc_id} lies outside its text")))?;
            // (its terms: `analyze_all`)
            Ok(PreparedChunk { ordinal: i as u32, text: piece.to_string(), at: Some((from, len)), vector: vector.clone().unwrap_or(own), terms: Default::default(), len: 0, part: NONE })
        });
        let chunks = chunks.collect::<Result<_>>()?;
        steps.push(Step::Space(Box::new(SpaceOp { space, op: Op::Put(PreparedDoc { doc_id, version, tenant, acl, attrs, chunks, of_row: OfRow::Texts }) })));
    }
    let mut docs = Vec::new();
    for s in &mut steps {
        let Step::Space(o) = s else { continue };
        if let SpaceOp { space, op: Op::Put(d) } = &mut **o {
            if d.of_row != OfRow::Nothing {
                docs.push((d, state.space(*space)?.analyzer));
            }
        }
    }
    analyze_all(docs);
    Ok(steps)
}

/// What of a row's document its row holds (see `OfRow`).
fn of_row(def: &RetrievalDef, table: &TableDef, key: &[u8], doc: &retrieval::RowDoc) -> OfRow {
    // (the name of a document leads back to its row; nothing is left out where it does not)
    if retrieval::key_of_name(table, &doc.name).as_deref() != Some(key) {
        return OfRow::Nothing;
    }
    match def.vectors {
        VectorSource::Column(_) => OfRow::TextsAndVector,
        _ => OfRow::Texts,
    }
}

/// A chunk of a row's document, to be analyzed with the others of its commit.
fn chunk_of_row(ordinal: usize, text: &str, place: Range<usize>, of_row: OfRow, vector: Vec<f32>) -> PreparedChunk {
    let at = (of_row != OfRow::Nothing).then_some((place.start as u32, place.len() as u32));
    PreparedChunk { ordinal: ordinal as u32, text: text[place].to_string(), at, vector, terms: Default::default(), len: 0, part: NONE }
}

/// Whether an index over a column would hold the same for both values. Vectors count as the
/// table counts them (`vectors::Arrays::is`): to the bit.
fn same(a: Option<&crate::value::Value>, b: Option<&crate::value::Value>) -> bool {
    match (a, b) {
        (Some(crate::value::Value::Vector(a)), Some(crate::value::Value::Vector(b))) => crate::vectors::same(a, b),
        _ => a == b,
    }
}

/// Ends the file's write transaction when a commit is over, however it ends (see
/// `Core::txn_ended`).
struct TxnEnd<'a>(&'a Core);

impl Drop for TxnEnd<'_> {
    fn drop(&mut self) {
        let txn = self.0.txn.lock().unwrap();
        self.0.txn_ended(&txn);
    }
}

fn validate_schema(schema: &Schema) -> Result<()> {
    if schema.dim > MAX_DIM {
        return Err(Error::Schema(format!("dim {} is above the maximum {MAX_DIM}", schema.dim)));
    }
    let mut names = BTreeSet::new();
    for (name, _) in &schema.attrs {
        let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !ok || name == "tenant" {
            return Err(Error::Schema(format!("bad attribute name {name:?}")));
        }
        if !names.insert(name) {
            return Err(Error::Schema(format!("attribute {name:?} declared twice")));
        }
    }
    Ok(())
}

/// Rows of a table, and bytes of their text, that one background commit fills into a new
/// generation.
const FILL_ROWS: u64 = 512;
const FILL_BYTES: usize = 4 << 20;

/// Chunks a commit must hold before their analysis is spread over threads.
const PARALLEL_ANALYSIS: usize = 256;

/// Analyze the text of every chunk the operations put: each chunk on its own, so a large
/// commit's chunks are shared out among the processor's threads (the analysis of a chunk
/// depends on nothing but its text).
fn analyze_all(mut docs: Vec<(&mut PreparedDoc, Analyzer)>) {
    let analyze = |docs: &mut [(&mut PreparedDoc, Analyzer)]| {
        for (d, analyzer) in docs {
            for c in &mut d.chunks {
                let _p = span(P::Analyze);
                c.terms = analyzer.count(&c.text, MAX_TERM);
                c.len = c.terms.tokens;
            }
        }
    };
    let chunks: usize = docs.iter().map(|(d, _)| d.chunks.len()).sum();
    let threads = if chunks >= PARALLEL_ANALYSIS { crate::state::available_threads().min(docs.len()) } else { 1 };
    if threads <= 1 {
        return analyze(&mut docs);
    }
    let per = docs.len().div_ceil(threads);
    std::thread::scope(|s| {
        for part in docs.chunks_mut(per) {
            s.spawn(|| analyze(part));
        }
    });
}

/// The documents that the operations put, each with the analyzer of its space.
fn puts<'o>(ops: &'o mut [SpaceOp], analyzers: &HashMap<u32, Analyzer>) -> Vec<(&'o mut PreparedDoc, Analyzer)> {
    let put = |o: &'o mut SpaceOp| match (&mut o.op, analyzers.get(&o.space)) {
        (Op::Put(d), Some(&a)) => Some((d, a)),
        _ => None,
    };
    ops.iter_mut().filter_map(put).collect()
}

pub(crate) fn prepare_chunk(analyzer: Analyzer, ordinal: u32, text: String, vector: Vec<f32>, part: u32) -> PreparedChunk {
    // a token longer than the dictionary's key limit is cut (deterministically)
    let terms = {
        let _p = span(P::Analyze);
        analyzer.count(&text, MAX_TERM)
    };
    let len = terms.tokens;
    PreparedChunk { ordinal, text, at: None, vector, terms, len, part }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit holds one of these for every row it writes, and hands each on several times
    /// before the row is in its table. (They were 288 bytes while a table's whole definition
    /// lay in the operation that creates it: a third of the time of a commit of short rows
    /// went into moving them.)
    #[test]
    fn what_a_commit_holds_for_a_row_is_small() {
        let (op, step) = (std::mem::size_of::<TableOp>(), std::mem::size_of::<Step>());
        assert!(op <= 72 && step <= 72, "TableOp {op}, Step {step}");
    }

    /// What a commit writes to the log is what a replay reads: one of every operation, as
    /// the commit holds it (`LogRef`, which borrows) and as the replay decodes it (`LogOp`),
    /// are the same bytes, and those bytes come back as the operations they were. The frame
    /// is as long as it was sized, and its payload begins behind the header's room.
    /// The index entries a transaction worked out are what its commit gives the tables
    /// (`Tables::take_entries`), and they are those its rows say: after every commit each
    /// index is held against the rows (`check`), and a database that replays the log, which
    /// works the entries out of the rows, answers the same through every index.
    #[test]
    fn the_entries_a_transaction_hands_on_are_those_of_its_rows() {
        use crate::store::io::{Io, SimIo};
        use crate::Value;
        let options = |io: &Arc<SimIo>| {
            let io: Arc<dyn Io> = io.clone();
            Options { io: Some(io), manual_embedding: true, checkpoint_bytes: Some(1 << 40), ..Options::default() }
        };
        let io = Arc::new(SimIo::new());
        let schema = Schema { dim: 4, attrs: Vec::new(), analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant };
        let db = Database::create_with("t.qsql", schema, options(&io)).unwrap();
        db.sql(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c REAL);
             CREATE INDEX ta ON t (a);
             CREATE UNIQUE INDEX tb ON t (b);
             CREATE INDEX tc ON t (c) WHERE a % 3 = 0;
             CREATE INDEX tl ON t (lower(b), a);
             CREATE TABLE w (k TEXT, n INTEGER, v TEXT, PRIMARY KEY (k, n)) WITHOUT ROWID;
             CREATE INDEX wv ON w (v);
             CREATE TABLE plain (id INTEGER PRIMARY KEY, x TEXT)",
            &[],
        )
        .unwrap();
        let answers = |db: &Database| -> Vec<Vec<Vec<Value>>> {
            [
                "SELECT id, a, b, c FROM t ORDER BY id",
                "SELECT a, id FROM t WHERE a >= -1000 ORDER BY a, id",
                "SELECT b, id FROM t WHERE b >= '' ORDER BY b",
                "SELECT c, id FROM t WHERE a % 3 = 0 AND c > -1000 ORDER BY c, id",
                "SELECT lower(b), a, id FROM t WHERE lower(b) >= '' ORDER BY lower(b), a, id",
                "SELECT k, n, v FROM w ORDER BY k, n",
                "SELECT v, k, n FROM w WHERE v >= '' ORDER BY v, k, n",
                "SELECT count(*) FROM plain",
            ]
            .iter()
            .map(|q| db.sql(q, &[]).unwrap_or_else(|e| panic!("{q}: {e}")).pop().unwrap().rows)
            .collect()
        };
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rand = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        let int = |n: u64| Value::Int(n as i64);
        let text = |n: u64| Value::Text(format!("B{n:04}"));
        for round in 0..60 {
            db.begin().unwrap();
            if round % 6 == 0 {
                // many rows in the order of their keys, their indexed values scattered
                // (after the numbers the table gave by itself; texts no other row has)
                let Value::Int(top) = db.sql("SELECT coalesce(max(id), 0) FROM t", &[]).unwrap()[0].rows[0][0] else { panic!("a number") };
                let next = (top as u64 + 1).max(1000);
                let rows: Vec<Vec<Value>> = (0..400).map(|i| vec![int(next + i), int(rand(50)), Value::Text(format!("u{:07}", (next + i) * 7919 % 1_000_003)), Value::Float(rand(1000) as f64 / 8.0)]).collect();
                assert_eq!(db.sql_many(None, "INSERT INTO t VALUES (?, ?, ?, ?)", &rows).unwrap(), 400);
            }
            for _ in 0..1 + rand(40) {
                // (a statement that fails takes back what it did, and the transaction goes on)
                let _ = match rand(12) {
                    0..=3 => db.sql("INSERT OR REPLACE INTO t VALUES (?, ?, ?, ?)", &[int(rand(300)), int(rand(50)), text(rand(400)), Value::Float(rand(1000) as f64 / 8.0)]),
                    4 => db.sql("INSERT INTO t (a, b, c) VALUES (?, ?, 1.5), (?, ?, NULL), (?, ?, 2.5)", &[int(rand(50)), text(rand(400)), Value::Null, text(rand(400)), int(rand(50)), text(rand(400))]),
                    5 => db.sql("UPDATE t SET a = ?, c = c + 1 WHERE id = ?", &[int(rand(50)), int(rand(300))]),
                    6 => db.sql("UPDATE OR REPLACE t SET b = ? WHERE id = ?", &[text(rand(400)), int(rand(300))]),
                    7 => db.sql("UPDATE t SET b = lower(b) WHERE a = ?", &[int(rand(50))]),
                    8 => db.sql("DELETE FROM t WHERE id BETWEEN ? AND ?", &{
                        let from = rand(300);
                        [int(from), int(from + rand(6))]
                    }),
                    9 => db.sql("INSERT OR REPLACE INTO w VALUES (?, ?, ?)", &[text(rand(20)), int(rand(8)), text(rand(30))]),
                    10 => db.sql("UPDATE w SET v = ? WHERE k = ?", &[text(rand(30)), text(rand(20))]),
                    _ => db.sql("DELETE FROM w WHERE n = ? AND k > ?", &[int(rand(8)), text(rand(20))]),
                };
            }
            if round % 7 == 3 {
                // a row that is put and taken away again, and one put back as it was
                db.sql("SAVEPOINT s; INSERT OR REPLACE INTO t VALUES (7, 1, 'gone', 0.5); DELETE FROM t WHERE id = 7; INSERT INTO plain (x) VALUES ('p')", &[]).unwrap();
                db.sql("INSERT OR REPLACE INTO t VALUES (8, 2, 'kept', 0.25); DELETE FROM t WHERE id = 8; INSERT INTO t VALUES (8, 2, 'kept', 0.25)", &[]).unwrap();
                if round % 2 == 0 {
                    db.sql("ROLLBACK TO s", &[]).unwrap();
                }
                db.sql("RELEASE s", &[]).unwrap();
            }
            if round % 10 == 9 {
                db.rollback().unwrap();
            } else {
                db.commit().unwrap();
            }
            db.check().unwrap_or_else(|e| panic!("round {round}: {e}"));
            if round % 13 == 5 {
                db.checkpoint().unwrap();
            }
        }
        let taken = db.state.read().unwrap().tables.taken;
        assert!(taken >= 50, "the commits of rows handed their entries on: {taken}");
        let mine = answers(&db);
        assert!(mine[0].len() > 2000 && mine[5].len() >= 10, "{} and {} rows", mine[0].len(), mine[5].len());
        // the log since the last checkpoint, replayed by another database
        let copy = Arc::new(SimIo::from_image(io.image()));
        let replayed = Database::open_with("t.qsql", options(&copy)).unwrap();
        assert_eq!(replayed.state.read().unwrap().tables.taken, 0);
        replayed.check().unwrap();
        assert_eq!(answers(&replayed), mine);
        // and a commit that changes the schema hands nothing on
        db.sql("BEGIN; INSERT INTO t VALUES (99999, 1, 'last', 1.0); CREATE INDEX tx ON t (c, a); INSERT INTO t VALUES (99998, 2, 'last but one', 2.0); COMMIT", &[]).unwrap();
        assert_eq!(db.state.read().unwrap().tables.taken, taken);
        db.check().unwrap();
    }

    #[test]
    fn a_commit_is_logged_as_it_is_replayed() {
        let vector = |n: usize| (0..n).map(|i| i as f32 * 0.25 - 1.0).collect::<Vec<f32>>();
        let chunk = |ordinal: u32, text: &str, v: Vec<f32>| PreparedChunk { ordinal, text: text.into(), at: None, vector: v, terms: Default::default(), len: 0, part: NONE };
        let doc = |id: &str| PreparedDoc {
            doc_id: id.into(),
            version: 7,
            tenant: "t".into(),
            acl: vec!["staff".into(), "board".into()],
            attrs: vec![AttrValue::Int(-3), AttrValue::Text("財務".into())],
            chunks: vec![chunk(0, "颱風停班停課", vector(5)), chunk(1, "", Vec::new()), chunk(2, "third", vector(300))],
            of_row: OfRow::Nothing,
        };
        // the same made of a row, whose text the chunks lie in
        let of_row = |of_row: OfRow| {
            let mut d = doc("c");
            d.chunks.iter_mut().zip([(0, 18), (19, 0), (4, 5)]).for_each(|(c, at)| c.at = Some(at));
            Step::Space(Box::new(SpaceOp { space: 9, op: Op::Put(PreparedDoc { of_row, ..d }) }))
        };
        let space = |space: u32, op: Op| Step::Space(Box::new(SpaceOp { space, op }));
        let steps = vec![
            space(0, Op::Put(doc("a"))),
            space(0, Op::Delete("a".into())),
            space(0, Op::Grant("a".into(), "staff".into())),
            space(0, Op::Revoke("a".into(), "staff".into())),
            space(0, Op::Members("alice".into(), vec!["staff".into(), "board".into()])),
            space(0, Op::Profile(Some("{\"weights\": [1, 2]}".into()))),
            space(0, Op::Profile(None)),
            Step::Table(TableOp::Put { table: 3, key: vec![1, 2, 3], row: (0..=255).collect() }),
            Step::Table(TableOp::Delete { table: 3, key: vec![9] }),
            // (numbers and lengths of one byte, of several, and nothing at all)
            Step::Table(TableOp::Put { table: u32::MAX, key: Vec::new(), row: Vec::new() }),
            Step::Table(TableOp::Put { table: 1 << 14, key: vec![0x80; 127], row: vec![0xFF; 128] }),
            Step::Table(TableOp::Put { table: 127, key: vec![7; 128], row: vec![1; 70_000] }),
            Step::Table(TableOp::Delete { table: 128, key: vec![0; 300] }),
            Step::Table(TableOp::Delete { table: 0, key: Vec::new() }),
            Step::Table(TableOp::DropTable(4)),
            Step::Table(TableOp::Filled { id: 5, after: Some(vec![7, 7]), rows: 1 << 40, done: true }),
            space(9, Op::Put(doc("b"))),
            space(9, Op::Delete("b".into())),
            space(9, Op::Grant("b".into(), "g".into())),
            space(9, Op::Revoke("b".into(), "g".into())),
            space(9, Op::Profile(Some("{}".into()))),
            space(9, Op::Members("bob".into(), Vec::new())),
            space(9, Op::Vectors(vec![("b".into(), 7, 2, vector(4)), ("c".into(), -1, 0, Vec::new())])),
            space(9, Op::Failed(vec![("b".into(), 7, 2)], "the model said no".into())),
            space(9, Op::Retry),
            space(9, Op::Meta { doc_id: "b".into(), acl: vec!["g".into()], attrs: vec![AttrValue::Text("x".into())] }),
            of_row(OfRow::Texts),
            of_row(OfRow::TextsAndVector),
        ];
        let frame = encode_frame(&steps);
        assert_eq!(frame.capacity(), frame.len(), "the frame is allocated once, at its size");
        assert!(frame[..WAL_FRAME_HEADER].iter().all(|&b| b == 0));
        let payload = &frame[WAL_FRAME_HEADER..];

        // the replay's types read it, and write the same bytes
        let logged: Vec<LogOp> = decode("log frame", payload).unwrap();
        assert_eq!(logged.len(), steps.len());
        assert_eq!(postcard::to_allocvec(&logged).unwrap(), payload);
        assert!(matches!(&logged[0], LogOp::Put { doc_id, version: 7, chunks, .. } if doc_id == "a" && chunks.len() == 3 && chunks[2] == (2, "third".to_string(), vector(300))));
        assert!(matches!(&logged[6], LogOp::FusionProfile(None)));
        assert!(matches!(&logged[7], LogOp::Table(TableOp::Put { table: 3, row, .. }) if row.len() == 256));
        assert!(matches!(&logged[9], LogOp::Table(TableOp::Put { table: u32::MAX, key, row }) if key.is_empty() && row.is_empty()));
        assert!(matches!(&logged[10], LogOp::Table(TableOp::Put { table: 16384, key, row }) if *key == vec![0x80; 127] && *row == vec![0xFF; 128]));
        assert!(matches!(&logged[11], LogOp::Table(TableOp::Put { table: 127, key, row }) if key.len() == 128 && *row == vec![1; 70_000]));
        assert!(matches!(&logged[12], LogOp::Table(TableOp::Delete { table: 128, key }) if *key == vec![0; 300]));
        assert!(matches!(&logged[13], LogOp::Table(TableOp::Delete { table: 0, key }) if key.is_empty()));
        // and the serializer writes each of them as the commit did, on its own too
        for s in &steps {
            let alone = encode_frame(std::slice::from_ref(s));
            assert_eq!(alone[WAL_FRAME_HEADER..], postcard::to_allocvec(&vec![Core::log_step(s)]).unwrap()[..]);
        }
        for x in [0u64, 1, 127, 128, 16383, 16384, (1 << 21) - 1, 1 << 21, u32::MAX as u64, 1 << 35, u64::MAX] {
            let mut out = Vec::new();
            varint(&mut out, x);
            assert_eq!(out, postcard::to_allocvec(&x).unwrap(), "{x}");
            assert_eq!(varint_len(x), out.len(), "{x}");
        }
        assert!(matches!(&logged[16], LogOp::In(9, inner) if matches!(&**inner, LogOp::Put { doc_id, .. } if doc_id == "b")));
        assert!(matches!(&logged[21], LogOp::Members(p, g) if p == "bob" && g.is_empty()));
        assert!(matches!(&logged[22], LogOp::Vectors(9, items) if items.len() == 2 && items[0].3 == vector(4)));
        assert!(matches!(&logged[24], LogOp::Retry(9)));
        assert!(matches!(&logged[25], LogOp::Meta(9, d, acl, attrs) if d == "b" && acl.len() == 1 && attrs.len() == 1));

        assert!(matches!(&logged[26], LogOp::Row { space: 9, doc_id, chunks, .. } if doc_id == "c" && chunks[0] == (0, 18, vector(5)) && chunks[2] == (4, 5, vector(300))));
        assert!(matches!(&logged[27], LogOp::Row { space: 9, chunks, .. } if *chunks == [(0, 18, vec![]), (19, 0, vec![]), (4, 5, vec![])]));

        // every kind of operation there is has been through it: a new kind does not compile
        // here until it is named, and fails until the commit above writes one
        fn kind(l: &LogOp) -> usize {
            match l {
                LogOp::Put { .. } => 0,
                LogOp::Delete(_) => 1,
                LogOp::Grant(..) => 2,
                LogOp::Revoke(..) => 3,
                LogOp::Members(..) => 4,
                LogOp::FusionProfile(_) => 5,
                LogOp::Table(_) => 6,
                LogOp::In(..) => 7,
                LogOp::Vectors(..) => 8,
                LogOp::Failed(..) => 9,
                LogOp::Retry(_) => 10,
                LogOp::Meta(..) => 11,
                LogOp::Row { .. } => 12,
            }
        }
        const KINDS: usize = 13;
        let mut seen: HashSet<usize> = logged.iter().map(kind).collect();
        // and inside a space's operation, the document operations again
        seen.extend(logged.iter().filter_map(|l| if let LogOp::In(_, inner) = l { Some(100 + kind(inner)) } else { None }));
        assert!((0..KINDS).all(|k| seen.contains(&k)), "a kind of logged operation this test does not write: {seen:?}");
        assert!([0, 1, 2, 3, 5].iter().all(|k| seen.contains(&(100 + k))), "{seen:?}");
    }
}

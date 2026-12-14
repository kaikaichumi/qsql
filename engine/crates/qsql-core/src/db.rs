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
use std::ops::Bound;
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
use crate::state::{Layout, Op, PreparedChunk, PreparedDoc, Space, SpaceOp, State};
use crate::table::{Fill, Overlay, RetrievalDef, TableOp, VectorSource, View};
use crate::store::io::{FileIo, Io};
use crate::store::{SparsePages, Store, StoreStats, PAGE, WAL_FRAME_HEADER};
use crate::text::Analyzer;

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
}

/// One operation of a commit, in the order the commit logs and applies them.
enum Step {
    Space(SpaceOp),
    Table(TableOp),
}

/// Choose the partitions of the new chunks of a commit (see `State::plan_partitions`).
fn plan(state: &State, steps: &mut [Step]) {
    state.plan_partitions(steps.iter_mut().filter_map(|s| match s {
        Step::Space(o) => Some(o),
        Step::Table(_) => None,
    }));
}

/// Apply a commit's operations. Each is let go as soon as the state holds what it brought:
/// the state takes its own copy of the rows and the documents, and a large commit used to
/// lie in memory twice until the last of it was applied.
fn apply_steps(state: &mut State, steps: Vec<Step>, csn: u64) -> Result<()> {
    for s in steps {
        match s {
            Step::Space(o) => state.apply(&o)?,
            Step::Table(t) => {
                let _p = span(P::TableApply);
                state.apply_table(&t)?
            }
        }
    }
    let _p = span(P::Finish);
    state.finish(csn, MAINTENANCE_BUDGET)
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
}

impl Txn {
    /// Whether the thread this transaction belongs to has ended without ending it. Nobody is
    /// left who could commit it or take it back, so it is taken back (`Core::end_abandoned`).
    /// It used to stay: every write of another thread then waited for the busy timeout and
    /// failed, until the process ended.
    fn abandoned(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| t.strong_count() == 0)
    }
}

/// The log frame of a commit: its operations, written once and at their size, behind the
/// room the store's header takes (`Store::wal_append_frame`). The operations are read where
/// they lie. On the way to a frame of 90 MiB (5,000 rows with vectors of 2048) a commit used
/// to take 286 MiB more: a copy of every operation and a buffer that doubled until it held
/// them, which was then copied into the frame.
fn encode_frame(steps: &[Step]) -> Vec<u8> {
    let ops: Vec<LogRef> = steps.iter().map(Core::log_step).collect();
    let size = postcard::experimental::serialized_size(&ops).expect("in-memory serialization cannot fail");
    let mut frame = Vec::with_capacity(WAL_FRAME_HEADER + size);
    frame.resize(WAL_FRAME_HEADER, 0);
    let frame = postcard::to_extend(&ops, frame).expect("in-memory serialization cannot fail");
    debug_assert_eq!(frame.len(), WAL_FRAME_HEADER + size);
    frame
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
    busy_timeout: Duration,
    /// SQL texts already parsed.
    pub(crate) parsed: crate::sql::Parsed,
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
}

/// A retrieval index claimed for embedding (`Core::claim_embedding`); released when dropped,
/// also when the model call or the commit fails.
struct EmbedClaim<'a> {
    core: &'a Core,
    id: u32,
}

impl Drop for EmbedClaim<'_> {
    fn drop(&mut self) {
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
        // the log since the last checkpoint, and the last measurements, so the next open is
        // fast and starts calibrated
        if !self.poisoned.load(Atomic::SeqCst) {
            if self.store.wal_bytes_since_checkpoint() > 0 || self.unsaved_measurements() {
                let _ = self.checkpoint();
            }
            // what the log and the pages written over left free goes back to the file system,
            // from a session that wrote a checkpoint (for its commits, for a log it found, or
            // just above). One that only read leaves the file as it is, byte for byte, however
            // much of it is free: nothing is written to a file for having been looked at, and
            // an earlier version's file stays one that version opens. Its free pages go with
            // the next session that writes, or with VACUUM.
            if !self.keep_free_pages && self.store.stats().checkpoints > 0 {
                // the log kept for replicas ends with the session
                self.store.set_log_retention(0);
                let s = self.store.stats();
                // free as well: the pages of the log's segment but one, which a compaction
                // leaves it (a megabyte once a megabyte has been written to the file, and
                // most of a file that holds little)
                let free = s.pages - s.used_pages.min(s.pages) + self.store.log_gain();
                if free >= CLOSE_FREE_MIN && free as f64 >= CLOSE_FREE_SHARE * s.pages as f64 {
                    let _serial = self.commit_lock.lock();
                    let _ = self.compact_locked(2, Some(CLOSE_MOVE_MAX), false);
                }
            }
        }
    }
}

/// Share of what the budget leaves after the resident structures that the page pool may take;
/// the rest is headroom for the allocator's own overhead and for query-time scratch (both
/// outside the counting allocator's view of live bytes; measured at 15-20% of the live heap
/// on Windows), so that the process stays within the budget, not just the engine's heap.
const POOL_SHARE: f64 = 0.875;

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
            let step = core.embed_round();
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
    fn assemble(path: PathBuf, store: Arc<Store>, mut state: State, options: &Options) -> Self {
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
            busy_timeout: options.busy_timeout.unwrap_or(BUSY_TIMEOUT),
            parsed: Default::default(),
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
        }
    }

    fn create_with(path: impl AsRef<Path>, schema: Schema, options: &Options) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        validate_schema(&schema)?;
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
        let db = Self::assemble(path, store, state, options);
        // the first checkpoint records the schema
        db.checkpoint()?;
        Ok(db)
    }

    fn open_with(path: impl AsRef<Path>, options: &Options) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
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
        Ok(Self::assemble(path, store, state, options))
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
                Op::Put(PreparedDoc { doc_id, version, tenant, acl, attrs, chunks: chunks.into_iter().map(|(ordinal, text, vector)| prepare_chunk(analyzer, ordinal, text, vector, NONE)).collect() })
            }
            LogOp::Delete(d) => Op::Delete(d),
            LogOp::Grant(d, g) => Op::Grant(d, g),
            LogOp::Revoke(d, g) => Op::Revoke(d, g),
            LogOp::Members(p, g) => Op::Members(p, g),
            LogOp::FusionProfile(json) => Op::Profile(json),
            LogOp::Vectors(space, items) => return Ok(Step::Space(SpaceOp { space, op: Op::Vectors(items) })),
            LogOp::Failed(space, items, error) => return Ok(Step::Space(SpaceOp { space, op: Op::Failed(items, error) })),
            LogOp::Retry(space) => return Ok(Step::Space(SpaceOp { space, op: Op::Retry })),
            LogOp::Meta(space, doc_id, acl, attrs) => return Ok(Step::Space(SpaceOp { space, op: Op::Meta { doc_id, acl, attrs } })),
            LogOp::In(..) => return Err(Error::Corrupt("log".into(), "a space operation inside another".into())),
        };
        Ok(Step::Space(SpaceOp { space, op }))
    }

    fn log_step(step: &Step) -> LogRef<'_> {
        let (space, op) = match step {
            Step::Table(t) => return LogRef::Table(t),
            Step::Space(o) => (o.space, &o.op),
        };
        let inner = match op {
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
        let _serial = self.commit_lock.lock();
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
        // decode before writing anything, so a bad frame leaves no trace
        let _: Vec<LogOp> = decode("log frame", payload)?;
        self.store.wal_append(csn, payload)?;
        let applied = {
            let mut st = self.state.write().unwrap();
            apply_logged(&mut st, csn, payload)
        };
        if let Err(e) = applied {
            self.poisoned.store(true, Atomic::SeqCst);
            return Err(e);
        }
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
            return Err(Error::Invalid("this database is a read-only replica".into()));
        }
        json.map(FusionProfile::parse).transpose()?;
        if self.in_transaction() {
            return Err(Error::TransactionActive);
        }
        self.commit_direct(vec![Step::Space(SpaceOp { space, op: Op::Profile(json.map(str::to_string)) })]).map(|_| ())
    }

    /// The installed fusion profile, as written.
    pub fn fusion_profile(&self) -> Option<String> {
        self.state.read().unwrap().base().profile.as_ref().map(|(j, _)| j.clone())
    }

    /// Log and apply operations that are a commit of their own and touch nothing a
    /// transaction stages (a fusion profile, vectors that arrived for waiting chunks).
    fn commit_direct(&self, steps: Vec<Step>) -> Result<u64> {
        self.check_poison()?;
        let _serial = self.commit_lock.lock();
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
        self.store.wal_append_frame(csn, encode_frame(&steps))?;
        let applied = {
            let mut state = self.state.write().unwrap();
            apply_steps(&mut state, steps, csn)
        };
        if let Err(e) = applied {
            self.poisoned.store(true, Atomic::SeqCst);
            return Err(e);
        }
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
        self.embed_round().map(|(p, _)| p)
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
    fn embed_round(&self) -> Result<(EmbedProgress, bool)> {
        self.check_poison()?;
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
            if self.embed_batch(&def, &mut out)? {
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
    /// committed its batch.
    fn claim_embedding(&self, id: u32) -> EmbedClaim<'_> {
        let mut now = self.embedding_now.lock().unwrap();
        while now.contains(&id) {
            now = self.embedded.wait(now).unwrap();
        }
        now.insert(id);
        EmbedClaim { core: self, id }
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
    fn embed_batch(&self, def: &Arc<RetrievalDef>, out: &mut EmbedProgress) -> Result<bool> {
        type Item = (String, i64, u32, String);
        let model = def.model.clone().unwrap_or_default();
        let Some(embedder) = self.embedder(&model) else { return Ok(false) };
        let _claim = self.claim_embedding(def.id);
        let batch: Vec<Item> = {
            let st = self.state.read().unwrap();
            match st.space(def.id) {
                Ok(sp) => sp.waiting(EMBED_BATCH)?,
                Err(_) => return Ok(true),
            }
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
            steps.push(Step::Space(SpaceOp { space: def.id, op: Op::Vectors(good) }));
        }
        if !bad.is_empty() {
            steps.push(Step::Space(SpaceOp { space: def.id, op: Op::Failed(bad, format!("embedding model {model:?}: {error}")) }));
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
            if !self.embed_batch(&def, &mut step)? || step.embedded + step.failed == 0 {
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
            let _serial = self.commit_lock.lock();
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
            analyze_all(&mut ops, &analyzers);
            let mut steps: Vec<Step> = ops.into_iter().map(Step::Space).collect();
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
                let own = doc.vector;
                let chunks = doc
                    .chunks
                    .into_iter()
                    .enumerate()
                    .map(|(i, text)| {
                        bytes += text.len();
                        // a model's vectors come afterwards, in the background
                        let vector = if matches!(def.vectors, VectorSource::Column(_)) { own.clone().unwrap_or_default() } else { Vec::new() };
                        PreparedChunk { ordinal: i as u32, text, vector, terms: Default::default(), len: 0, part: NONE }
                    })
                    .collect();
                ops.push(SpaceOp { space: def.id, op: Op::Put(PreparedDoc { doc_id: doc.name, version: csn as i64, tenant: doc.tenant, acl: doc.acl, attrs: doc.attrs, chunks }) });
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
            return Err(Error::Invalid("this database is a read-only replica".into()));
        }
        self.commit_direct(vec![Step::Space(SpaceOp { space, op: Op::Retry })])?;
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
        }
    }

    pub fn begin(&self) -> Result<()> {
        self.check_poison()?;
        if self.read_only {
            return Err(Error::Invalid("this database is a read-only replica; commits arrive from its primary".into()));
        }
        let owner = me();
        // a transaction of this thread ends with the thread (one that is ending already has
        // ended); a host's own owner is not a thread
        let thread = ACTING.with(|a| a.get()).is_none().then(|| ALIVE.try_with(Arc::downgrade).unwrap_or_default());
        // one writer at a time, in the order they asked: wait for the transactions of the
        // threads before this one to end
        let deadline = Instant::now() + self.busy_timeout;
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
                    *txn = Some(Txn { owner, thread, ops: Vec::new(), overlay: Overlay::new(catalog) });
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
                        return Err(Error::Busy(format!("another thread has held the write transaction for {:?}; this one gave up waiting", self.busy_timeout)));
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
                let _ = self.rollback();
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
    /// transaction stays open.
    pub(crate) fn write_tables<T>(&self, f: impl FnOnce(&State, &mut Overlay) -> Result<T>) -> Result<T> {
        self.check_poison()?;
        let owner = me();
        let mut txn = self.txn.lock().unwrap();
        let t = txn.as_mut().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?;
        let st = self.state.read().unwrap();
        t.overlay.begin_statement();
        let out = f(&st, &mut t.overlay);
        if out.is_err() {
            t.overlay.rollback_statement();
        }
        out
    }

    /// Run one reading statement over one consistent state; with `own`, through the open
    /// transaction's uncommitted table changes.
    pub(crate) fn read_tables<T>(&self, own: bool, f: impl FnOnce(&State, Option<&Overlay>) -> Result<T>) -> Result<T> {
        self.check_poison()?;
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
        let owner = me();
        let mut txn = self.txn.lock().unwrap();
        if !txn.as_ref().is_some_and(|t| t.owner == owner) {
            return Err(Error::NoTransaction);
        }
        *txn = None;
        self.txn_over.notify_all();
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
        let _serial = self.commit_lock.lock();
        let owner = me();
        let mut guard = self.txn.lock().unwrap();
        let (derived, waiting) = {
            let _p = span(P::Derive);
            self.derive(&guard.as_ref().filter(|t| t.owner == owner).ok_or(Error::NoTransaction)?.overlay)?
        };
        let Txn { ops, overlay, .. } = guard.take().expect("checked above");
        drop(guard);
        // the next writer may begin: its commit waits for this one's (the commit lock)
        self.txn_over.notify_all();
        let mut steps: Vec<Step> = ops.into_iter().map(|op| Step::Space(SpaceOp { space: 0, op })).collect();
        steps.extend(overlay.into_ops().into_iter().map(Step::Table));
        if steps.is_empty() && derived.is_empty() {
            return Ok(self.state.read().unwrap().csn);
        }
        let csn = {
            let st = self.state.read().unwrap();
            let csn = st.csn + 1;
            // a row's document carries the number of the commit that wrote it
            steps.extend(derived.into_iter().map(|mut o| {
                if let Op::Put(d) = &mut o.op {
                    d.version = csn as i64;
                }
                Step::Space(o)
            }));
            plan(&st, &mut steps);
            csn
        };
        let frame = {
            let _p = span(P::LogEncode);
            encode_frame(&steps)
        };
        {
            let _p = span(P::WalAppend);
            self.store.wal_append_frame(csn, frame)?;
        }
        let applied = {
            let _p = span(P::Apply);
            let mut state = self.state.write().unwrap();
            apply_steps(&mut state, steps, csn)
        };
        if let Err(e) = applied {
            // the commit is durable; the state in memory is not trusted any more
            self.poisoned.store(true, Atomic::SeqCst);
            return Err(e);
        }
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
                        (Some(sp), VectorSource::Model { .. }) => sp.doc_chunks(&doc.name)?.into_iter().collect(),
                        _ => HashMap::new(),
                    };
                    let mut chunks = Vec::with_capacity(doc.chunks.len());
                    for (i, text) in doc.chunks.into_iter().enumerate() {
                        let vector = match def.vectors {
                            VectorSource::None => Vec::new(),
                            VectorSource::Column(_) => doc.vector.clone().unwrap_or_default(),
                            VectorSource::Model { asynchronous } => match old.get(&text) {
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
                        chunks.push(PreparedChunk { ordinal: i as u32, text, vector, terms: Default::default(), len: 0, part: NONE });
                    }
                    ops.push(SpaceOp { space: def.id, op: Op::Put(PreparedDoc { doc_id: doc.name, version: 0, tenant: doc.tenant, acl: doc.acl, attrs: doc.attrs, chunks }) });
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
                                        let changed: Vec<u32> = (0..row.len() as u32).filter(|&c| def.reads(c) && before.get(c as usize) != row.get(c as usize)).collect();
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
        analyze_all(&mut ops, &analyzers);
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
        let _serial = self.commit_lock.lock();
        self.checkpoint_locked()
    }

    fn checkpoint_locked(&self) -> Result<()> {
        let _p = span(P::Checkpoint);
        let mut st = self.state.write().unwrap();
        let mut cp = self.store.checkpoint();
        let bytes = st.checkpoint(&mut cp)?;
        let released = {
            let _p = span(P::CpFinish);
            cp.finish(&bytes, st.csn)?
        };
        // no reader holds a reference to the old pages: they take the state's read lock
        self.store.release(released);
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
        let _serial = self.commit_lock.lock();
        let before = self.store.file_len()?;
        // what a version before E14 wrote in the layouts it had is written as now, which
        // takes less room: in one checkpoint, so that the file holds each part either way
        let bring_up = self.state.write().unwrap().bring_up();
        // what is in memory only goes to the file first; the pages it replaces become free
        if bring_up || self.store.wal_bytes_since_checkpoint() > 0 || self.unsaved_measurements() {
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
        Ok(before.saturating_sub(self.store.file_len()?))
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
            let mut st = self.state.write().unwrap();
            let mut cp = self.store.compaction(max_pages, stuck, leave, sparse);
            let bytes = st.checkpoint(&mut cp)?;
            let released = cp.finish(&bytes, st.csn)?;
            let (moved, was_stuck) = (released.moved(), stuck);
            stuck = released.stuck();
            self.store.release(released);
            drop(st);
            self.store.pack_kept_log()?;
            self.store.truncate_tail()?;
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
        Ok(PreparedDoc { doc_id: doc.doc_id, version: doc.version, tenant: doc.tenant, acl: acl.into_iter().collect(), attrs, chunks })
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
        let out = {
            let st = self.state.read().unwrap();
            self.search_in(st.base(), q, None)
        };
        self.rebudget();
        out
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
        self.state.read().unwrap().base().acl_pairs()
    }

    /// Verify the approximate index's invariants (every live chunk indexed exactly once, no
    /// dead member, consistent position maps).
    /// Where the bytes of the file are, as of the last checkpoint: one line per kind of data
    /// (megabytes, items), then how the file's pages are used.
    pub fn storage_report(&self) -> String {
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
        for (id, sp) in self.state.read().unwrap().spaces() {
            sp.check_ann().map_err(|e| Error::Corrupt(format!("the approximate index of space {id}"), e))?;
            sp.check_lexical().map_err(|e| Error::Corrupt(format!("the lexical index of space {id}"), e))?;
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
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
    if csn != state.csn + 1 {
        return Err(Error::Corrupt("log".into(), format!("commit {csn} follows {}", state.csn)));
    }
    let logged: Vec<LogOp> = decode("log frame", payload)?;
    let mut fresh = HashMap::new();
    let mut steps = Vec::with_capacity(logged.len());
    for op in logged {
        steps.push(Core::replay_step(state, &mut fresh, op)?);
    }
    plan(state, &mut steps);
    apply_steps(state, steps, csn)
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
fn analyze_all(ops: &mut [SpaceOp], analyzers: &HashMap<u32, Analyzer>) {
    let analyze = |ops: &mut [SpaceOp]| {
        for o in ops {
            let (Op::Put(d), Some(&analyzer)) = (&mut o.op, analyzers.get(&o.space)) else { continue };
            for c in &mut d.chunks {
                let _p = span(P::Analyze);
                c.terms = analyzer.count(&c.text, MAX_TERM);
                c.len = c.terms.tokens;
            }
        }
    };
    let chunks: usize = ops.iter().map(|o| if let Op::Put(d) = &o.op { d.chunks.len() } else { 0 }).sum();
    let threads = if chunks >= PARALLEL_ANALYSIS { crate::state::available_threads().min(ops.len()) } else { 1 };
    if threads <= 1 {
        return analyze(ops);
    }
    let per = ops.len().div_ceil(threads);
    std::thread::scope(|s| {
        for part in ops.chunks_mut(per) {
            s.spawn(|| analyze(part));
        }
    });
}

pub(crate) fn prepare_chunk(analyzer: Analyzer, ordinal: u32, text: String, vector: Vec<f32>, part: u32) -> PreparedChunk {
    // a token longer than the dictionary's key limit is cut (deterministically)
    let terms = {
        let _p = span(P::Analyze);
        analyzer.count(&text, MAX_TERM)
    };
    let len = terms.tokens;
    PreparedChunk { ordinal, text, vector, terms, len, part }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a commit writes to the log is what a replay reads: one of every operation, as
    /// the commit holds it (`LogRef`, which borrows) and as the replay decodes it (`LogOp`),
    /// are the same bytes, and those bytes come back as the operations they were. The frame
    /// is as long as it was sized, and its payload begins behind the header's room.
    #[test]
    fn a_commit_is_logged_as_it_is_replayed() {
        let vector = |n: usize| (0..n).map(|i| i as f32 * 0.25 - 1.0).collect::<Vec<f32>>();
        let chunk = |ordinal: u32, text: &str, v: Vec<f32>| PreparedChunk { ordinal, text: text.into(), vector: v, terms: Default::default(), len: 0, part: NONE };
        let doc = |id: &str| PreparedDoc {
            doc_id: id.into(),
            version: 7,
            tenant: "t".into(),
            acl: vec!["staff".into(), "board".into()],
            attrs: vec![AttrValue::Int(-3), AttrValue::Text("財務".into())],
            chunks: vec![chunk(0, "颱風停班停課", vector(5)), chunk(1, "", Vec::new()), chunk(2, "third", vector(300))],
        };
        let space = |space: u32, op: Op| Step::Space(SpaceOp { space, op });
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
        assert!(matches!(&logged[11], LogOp::In(9, inner) if matches!(&**inner, LogOp::Put { doc_id, .. } if doc_id == "b")));
        assert!(matches!(&logged[16], LogOp::Members(p, g) if p == "bob" && g.is_empty()));
        assert!(matches!(&logged[17], LogOp::Vectors(9, items) if items.len() == 2 && items[0].3 == vector(4)));
        assert!(matches!(&logged[19], LogOp::Retry(9)));
        assert!(matches!(&logged[20], LogOp::Meta(9, d, acl, attrs) if d == "b" && acl.len() == 1 && attrs.len() == 1));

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
            }
        }
        const KINDS: usize = 12;
        let mut seen: HashSet<usize> = logged.iter().map(kind).collect();
        // and inside a space's operation, the document operations again
        seen.extend(logged.iter().filter_map(|l| if let LogOp::In(_, inner) = l { Some(100 + kind(inner)) } else { None }));
        assert!((0..KINDS).all(|k| seen.contains(&k)), "a kind of logged operation this test does not write: {seen:?}");
        assert!([0, 1, 2, 3, 5].iter().all(|k| seen.contains(&(100 + k))), "{seen:?}");
    }
}

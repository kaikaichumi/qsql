//! Posting lists and BM25 top-k with bound-based early termination.
//!
//! Each term's postings are a sorted base run plus a small sorted delta run of recent changes,
//! merged into the base when the delta outgrows a share of it. An insert is an entry of the
//! delta; so is a delete, as a tombstone (frequency 0) that hides the base's posting of that
//! slot until the merge drops both. A commit's changes to a term are applied together (see
//! `Postings::apply`), a change never reads or rewrites the base, and a search reads two
//! sorted runs per term. In the file the base is packed (about 5 bytes a posting), the delta
//! is 12 bytes a posting, and a term of at most `INLINE` postings has no run at all: they are
//! in its row (E9).
//!
//! A posting carries the chunk's length and statistics scope along with the frequency, so a
//! walk needs nothing per chunk beyond the posting itself (E5.5; before, it read two per-chunk
//! columns at random for every posting).
//!
//! Since E5 a run is a blob in the store once a checkpoint has written it. Since E5.5 what a
//! term keeps besides its runs (their addresses, the bound frontier, the document frequency
//! per scope) is a fixed row in a paged array (`META_ROW` words) rather than a resident
//! structure, so the memory of the index does not grow with the vocabulary: a term is in
//! memory only while it is changed (until the next checkpoint) or, without a budget, while a
//! query holds it warm.
//!
//! A query reads a term's runs as they are in memory, shared with the term and with the other
//! queries (E12). A term that queries ask for is decoded once: what they hold of it goes with
//! the term when a commit opens it for a change, the queries after the commit read the term's
//! own runs, and the checkpoint that writes the term hands them back to the queries. Before,
//! every query of a changed term decoded its base run and copied it, and the first query
//! after a checkpoint decoded every changed term again; with writes and queries going on
//! together that was most of a query's time.
//!
//! A search takes the query terms in decreasing order of their bound (the largest BM25 weight
//! any chunk could get from the term, over every statistics scope) and accumulates each term's
//! postings into per-chunk scores, term at a time, until the bounds of the terms still to come
//! cannot lift an untouched chunk to the k-th score so far. From then on only the chunks whose
//! accumulated score plus the remaining bounds can still reach it are followed, and the
//! remaining terms are looked up for those alone. For Chinese queries this is what matters:
//! the bigrams carry the score and are walked, the single characters (in most chunks, with
//! tiny weights) are looked up for a few thousand survivors instead of being walked for every
//! chunk. The survivors are then scored exactly, summing in query-term order, so the scores
//! are bit for bit those of the plain formula and the answer is exactly the top k.
//!
//! When the eligible set is small next to the postings, the eligible chunks are scored one by
//! one instead, each abandoned as soon as its partial score plus the remaining bounds falls
//! short ("filter first").

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::bitmap::Bitmap;
use crate::error::{Error, Result};
use crate::store::{BlobRef, Checkpoint, Pod, Store};

pub const K1: f64 = 1.2;
pub const B: f64 = 0.75;
/// A delta run merges into its base once it holds more than this many postings and more than
/// an eighth of the base.
const DELTA_MIN: usize = 256;
/// Filter first when the eligible chunks times the query terms is below this share of the
/// postings a term-at-a-time walk would read.
/// A lookup costs many times a posting read in passing, and every eligible chunk gets one per
/// essential term: at a half (the value before E10), a filter that let 3% of a million chunks
/// through took four times as long this way as walking the terms.
const FILTER_FIRST_SHARE: f64 = 1.0 / 16.0;
/// A chunk is abandoned only when its partial score plus the remaining bounds is below the
/// threshold by more than this relative margin, so rounding in the partial sums (which are not
/// in query-term order) can never drop a chunk the exact ranking keeps.
const PRUNE_MARGIN: f64 = 1e-9;
/// A posting lookup (binary search) costs about this many sequential posting reads; decides
/// whether a term is looked up for the survivors or walked against a survivor mask.
const LOOKUP_COST: usize = 24;
/// Frequencies below `FRONT - 1` have their own frontier entry (the shortest chunk with that
/// frequency); `FRONT - 1` and above share the last entry, bounded with the largest frequency
/// seen, which is looser but still a bound.
pub const FRONT: usize = 8;
/// The largest frequency and chunk length a posting records; larger values saturate.
pub const MAX_TF: u32 = u16::MAX as u32;
pub const MAX_LEN: u32 = u16::MAX as u32;
/// Document frequencies of up to this many scopes are kept in the term's row itself; more go
/// to a blob.
const DF_INLINE: usize = 2;
/// Words of a term's row: two runs (address, entries), the live postings, the df blob or
/// inline (scope, df) pairs, the frontier and a last word with the largest frequency, how the
/// base run is written and the marks of a row written since E9; or, for a term of at most
/// `INLINE` postings, the postings themselves and that last word (see `Postings::to_row`).
pub const META_ROW: usize = 4 + 1 + 1 + 4 + 1 + 4 + 2 * DF_INLINE + FRONT + 1;
const ROW_FRONT: usize = 15 + 2 * DF_INLINE;

/// BM25 statistics of one scope (a tenant, or the whole collection): chunks and their total
/// length. Document frequencies live with the terms.
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
pub struct ScopeStats {
    pub n: u64,
    pub total_len: u64,
}

impl ScopeStats {
    pub fn avg_len(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.total_len as f64 / self.n as f64
        }
    }

    pub fn idf(&self, df: u32) -> f64 {
        let (n, df) = (self.n as f64, df as f64);
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }
}

/// The BM25 weight of a term with frequency `tf` in a chunk of `len` tokens.
pub fn weight(idf: f64, tf: u32, len: u32, avg: f64) -> f64 {
    let tf = tf as f64;
    let norm = if avg > 0.0 { len as f64 / avg } else { 0.0 };
    idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * norm))
}

/// One posting: the chunk, the term's frequency in it, the chunk's length and its statistics
/// scope. Frequency 0 marks an entry that stands for no posting: in a delta run, a tombstone
/// (the base's posting for that slot is gone); in a base run written before E9, a posting
/// deleted in place.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Posting {
    pub slot: u32,
    pub tf: u16,
    pub len: u16,
    pub scope: u32,
}

// SAFETY: four plain integers, 4-aligned, valid for every bit pattern
unsafe impl Pod for Posting {}

const POSTING_BYTES: usize = 12;
/// How a run's blob is written: 12 bytes per posting, or packed (see `pack`).
const RAW: u8 = 0;
const PACKED: u8 = 1;
/// Packed in blocks with a directory (see `pack_blocks`), for a run of more than `BLOCKED_MIN`
/// postings.
const BLOCKED: u8 = 2;
/// Postings in a block.
const BLOCK: usize = 128;
const BLOCKED_MIN: usize = 1024;
/// Bytes before the directory of a run in blocks.
const BLOCKED_HEAD: usize = 5;
/// A term with at most this many postings keeps them in its row and has no blob.
pub const INLINE: usize = 8;
/// At a checkpoint, a changed term with at most this many entries is written as one run.
const SMALL: usize = 256;
/// Marks a row written since E9 (in the word that held only the largest frequency before).
const ROW_V2: u32 = 1 << 31;
const ROW_INLINE: u32 = 1 << 30;

fn encode_run(v: &[Posting]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * POSTING_BYTES);
    for p in v {
        out.extend_from_slice(&p.slot.to_le_bytes());
        out.extend_from_slice(&p.tf.to_le_bytes());
        out.extend_from_slice(&p.len.to_le_bytes());
        out.extend_from_slice(&p.scope.to_le_bytes());
    }
    out
}

fn decode_run(b: &[u8]) -> Vec<Posting> {
    b.chunks_exact(POSTING_BYTES)
        .map(|c| Posting {
            slot: u32::from_le_bytes(c[..4].try_into().unwrap()),
            tf: u16::from_le_bytes(c[4..6].try_into().unwrap()),
            len: u16::from_le_bytes(c[6..8].try_into().unwrap()),
            scope: u32::from_le_bytes(c[8..].try_into().unwrap()),
        })
        .collect()
}

#[inline]
pub(crate) fn put_varint(out: &mut Vec<u8>, mut x: u32) {
    while x >= 0x80 {
        out.push(x as u8 | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

#[inline]
pub(crate) fn get_varint(b: &[u8], at: &mut usize) -> Option<u32> {
    let mut x = 0u32;
    let mut shift = 0;
    loop {
        let byte = *b.get(*at)?;
        *at += 1;
        x |= ((byte & 0x7F) as u32) << shift;
        if byte < 0x80 {
            return Some(x);
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
}

/// One posting in its packed form: the gap from `prev` (a variable-length integer, seven bits
/// a byte: one byte for a gap below 128), the frequency (one byte; 255 followed by two bytes
/// for a frequency of 255 or more), the chunk's length (two bytes) and, unless the whole run
/// has one statistics scope, the scope.
#[inline]
fn put_posting(out: &mut Vec<u8>, p: &Posting, prev: u32, one_scope: bool) {
    put_varint(out, p.slot - prev);
    if p.tf < 255 {
        out.push(p.tf as u8);
    } else {
        out.push(255);
        out.extend_from_slice(&p.tf.to_le_bytes());
    }
    out.extend_from_slice(&p.len.to_le_bytes());
    if !one_scope {
        put_varint(out, p.scope);
    }
}

/// A run packed for the file: postings sorted by slot, one after the other (see
/// `put_posting`). The first byte tells whether every posting has the same statistics scope,
/// which then follows once. About 4 to 5 bytes a posting instead of 12, laid out so that
/// decoding costs about a nanosecond a posting.
fn pack(v: &[Posting]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 5 + 8);
    let one_scope = v.windows(2).all(|w| w[0].scope == w[1].scope);
    out.push(one_scope as u8);
    if one_scope {
        put_varint(&mut out, v.first().map_or(0, |p| p.scope));
    }
    let mut prev = 0u32;
    for p in v {
        put_posting(&mut out, p, prev, one_scope);
        prev = p.slot;
    }
    out
}

/// The longest packed posting: a gap and a scope of five bytes each, a long frequency, a
/// length.
const PACKED_MAX: usize = 5 + 3 + 2 + 5;

/// A variable-length integer at the start of `w`, which holds at least five bytes: the value
/// and the bytes it took.
#[inline(always)]
fn varint_in(w: &[u8]) -> Option<(u32, usize)> {
    let first = w[0];
    if first < 0x80 {
        return Some((first as u32, 1));
    }
    let mut x = (first & 0x7F) as u32;
    for i in 1..5 {
        let byte = w[i];
        x |= ((byte & 0x7F) as u32) << (7 * i);
        if byte < 0x80 {
            return Some((x, i + 1));
        }
    }
    None
}

/// Decode `n` packed postings from `b[at..]`, the first one's gap counted from `slot`, onto
/// the end of `out`; where the last one ends, or None if they do not decode.
fn unpack_into(b: &[u8], mut at: usize, n: usize, mut slot: u32, one_scope: bool, common: u32, out: &mut Vec<Posting>) -> Option<usize> {
    let mut left = n;
    // while a whole longest posting fits in what is left, read without checking each byte
    while left > 0 && b.len() - at >= PACKED_MAX {
        let w = &b[at..at + PACKED_MAX];
        let (gap, mut i) = varint_in(w)?;
        slot = slot.checked_add(gap)?;
        let mut tf = w[i] as u16;
        i += 1;
        if tf == 255 {
            tf = u16::from_le_bytes([w[i], w[i + 1]]);
            i += 2;
        }
        let len = u16::from_le_bytes([w[i], w[i + 1]]);
        i += 2;
        let scope = if one_scope {
            common
        } else {
            let (sc, used) = varint_in(&w[i..])?;
            i += used;
            sc
        };
        out.push(Posting { slot, tf, len, scope });
        at += i;
        left -= 1;
    }
    // the last few postings, byte by byte
    while left > 0 {
        slot = slot.checked_add(get_varint(b, &mut at)?)?;
        let mut tf = *b.get(at)? as u16;
        at += 1;
        if tf == 255 {
            tf = u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]);
            at += 2;
        }
        let len = u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]);
        at += 2;
        let scope = if one_scope { common } else { get_varint(b, &mut at)? };
        out.push(Posting { slot, tf, len, scope });
        left -= 1;
    }
    Some(at)
}

fn unpack(b: &[u8], n: usize) -> Option<Vec<Posting>> {
    let one_scope = *b.first()? == 1;
    let mut at = 1;
    let common = if one_scope { get_varint(b, &mut at)? } else { 0 };
    let mut out = Vec::with_capacity(n);
    let end = unpack_into(b, at, n, 0, one_scope, common, &mut out)?;
    (end == b.len()).then_some(out)
}

/// A long run packed in blocks (E10), so that a search can read the part of it that it needs:
/// a byte telling whether the run has one statistics scope, that scope (four bytes), a
/// directory with the last slot and the end of each block of `BLOCK` postings (eight bytes a
/// block), then the postings as in `pack`, one block after the other (the gaps run on across
/// blocks).
fn pack_blocks(v: &[Posting]) -> Vec<u8> {
    let one_scope = v.windows(2).all(|w| w[0].scope == w[1].scope);
    let blocks = v.len().div_ceil(BLOCK);
    let mut out = Vec::with_capacity(BLOCKED_HEAD + blocks * 8 + v.len() * 5);
    out.push(one_scope as u8);
    out.extend_from_slice(&(if one_scope { v.first().map_or(0, |p| p.scope) } else { 0 }).to_le_bytes());
    out.resize(BLOCKED_HEAD + blocks * 8, 0);
    let payload = out.len();
    let mut prev = 0u32;
    for (b, block) in v.chunks(BLOCK).enumerate() {
        for p in block {
            put_posting(&mut out, p, prev, one_scope);
            prev = p.slot;
        }
        let at = BLOCKED_HEAD + b * 8;
        let end = (out.len() - payload) as u32;
        out[at..at + 4].copy_from_slice(&prev.to_le_bytes());
        out[at + 4..at + 8].copy_from_slice(&end.to_le_bytes());
    }
    out
}

/// Every posting of a run packed in blocks.
fn unpack_blocks(b: &[u8], n: usize) -> Option<Vec<Posting>> {
    let payload = BLOCKED_HEAD + n.div_ceil(BLOCK) * 8;
    if b.len() < payload {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    let end = unpack_into(b, payload, n, 0, b[0] == 1, u32::from_le_bytes(b[1..5].try_into().unwrap()), &mut out)?;
    (end == b.len()).then_some(out)
}

/// A run packed in blocks, opened for a search: its directory is in memory, a block is read
/// from the store (through the page pool, each page checked) when the search asks for it.
pub struct Blocks {
    blob: BlobRef,
    n: usize,
    one_scope: bool,
    scope: u32,
    /// Per block: its last slot, and where it ends among the packed postings.
    dir: Vec<(u32, u32)>,
}

impl Blocks {
    fn open(store: &Store, blob: BlobRef, n: usize) -> Result<Blocks> {
        let head = BLOCKED_HEAD + n.div_ceil(BLOCK) * 8;
        if n == 0 || (blob.len as usize) < head {
            return Err(Error::Corrupt("postings".into(), format!("a run of {n} postings in blocks: shorter than its directory")));
        }
        let mut b = vec![0u8; head];
        store.read_blob_range(blob, 0, &mut b)?;
        Self::parse(blob, n, &b)
    }

    /// The run at `blob` from its first bytes `b`: the head and the directory.
    fn parse(blob: BlobRef, n: usize, b: &[u8]) -> Result<Blocks> {
        let corrupt = |why: &str| Error::Corrupt("postings".into(), format!("a run of {n} postings in blocks: {why}"));
        let head = BLOCKED_HEAD + n.div_ceil(BLOCK) * 8;
        if n == 0 || b.len() != head || (blob.len as usize) < head {
            return Err(corrupt("shorter than its directory"));
        }
        let word = |c: &[u8]| u32::from_le_bytes(c.try_into().unwrap());
        let dir: Vec<(u32, u32)> = b[BLOCKED_HEAD..].chunks_exact(8).map(|c| (word(&c[..4]), word(&c[4..]))).collect();
        if dir.windows(2).any(|w| w[0].0 >= w[1].0 || w[0].1 >= w[1].1) || dir.last().map(|d| d.1 as usize) != Some(blob.len as usize - head) {
            return Err(corrupt("its directory is out of order"));
        }
        Ok(Blocks { blob, n, one_scope: b[0] == 1, scope: word(&b[1..5]), dir })
    }

    fn blocks(&self) -> usize {
        self.dir.len()
    }

    /// Decode block `b` into `out`; `bytes` is working space.
    fn read(&self, store: &Store, b: usize, bytes: &mut Vec<u8>, out: &mut Vec<Posting>) -> Result<()> {
        let (before, start) = if b == 0 { (0, 0) } else { self.dir[b - 1] };
        let (last, end) = self.dir[b];
        let count = if b + 1 < self.dir.len() { BLOCK } else { self.n - BLOCK * (self.dir.len() - 1) };
        bytes.clear();
        bytes.resize((end - start) as usize, 0);
        store.read_blob_range(self.blob, BLOCKED_HEAD + self.dir.len() * 8 + start as usize, bytes)?;
        out.clear();
        match unpack_into(bytes, 0, count, before, self.one_scope, self.scope, out) {
            Some(used) if used == bytes.len() && out.last().map(|p| p.slot) == Some(last) => Ok(()),
            _ => Err(Error::Corrupt("postings".into(), format!("block {b} of a run of {} postings does not decode", self.n))),
        }
    }

    fn resident_bytes(&self) -> usize {
        self.dir.capacity() * 8 + 64
    }
}

fn encode_df(v: &[(u32, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 8);
    for &(s, df) in v {
        out.extend_from_slice(&s.to_le_bytes());
        out.extend_from_slice(&df.to_le_bytes());
    }
    out
}

fn decode_df(b: &[u8]) -> Vec<(u32, u32)> {
    b.chunks_exact(8).map(|c| (u32::from_le_bytes(c[..4].try_into().unwrap()), u32::from_le_bytes(c[4..].try_into().unwrap()))).collect()
}

/// A run's entries in memory.
#[derive(Default)]
enum Mem {
    #[default]
    None,
    /// The term's own: no query has asked for the run, and nothing more is kept for it than
    /// before queries shared runs.
    Own(Vec<Posting>),
    /// Shared with the queries that read the run: they hold references, not copies, and a
    /// change copies the entries only if a query still holds one (none does: a change has
    /// the state to itself).
    Shared(Arc<Vec<Posting>>),
}

/// One sorted run of postings: a blob once checkpointed (or, for a few postings, part of the
/// term's row), in memory while changed.
///
/// A run that queries read is shared with them (E12). A run no query asks for stays the
/// term's own vector, as it was before: most terms a commit changes are never asked for, and
/// a reference count each would cost every write a few percent for nothing.
#[derive(Default)]
pub struct Run {
    blob: BlobRef,
    /// Entries in the blob.
    len: u32,
    /// How the blob is written (`RAW`, `PACKED` or `BLOCKED`).
    kind: u8,
    mem: Mem,
    dirty: bool,
    /// What the first query to read the run made of it, for itself and the next ones: the
    /// blob decoded (`mem` is None), or a copy of the term's own entries. The next change
    /// takes it over as the run's entries (`Mem::Shared`), so a run is decoded or copied for
    /// queries once, however often it changes afterwards.
    view: OnceLock<Arc<Vec<Posting>>>,
    /// The directory of a blob in blocks, kept from the first query that opened it.
    blocks: OnceLock<Arc<Blocks>>,
}

impl Run {
    fn at(blob: BlobRef, len: u32, kind: u8) -> Self {
        Run { blob, len, kind, ..Run::default() }
    }

    /// A run that lives in its term's row.
    fn inline(v: Vec<Posting>) -> Self {
        Run { blob: BlobRef::NONE, len: v.len() as u32, kind: RAW, mem: Mem::Own(v), ..Run::default() }
    }

    /// The entries in memory: the run's, or what a query decoded of its blob.
    fn held(&self) -> Option<&[Posting]> {
        match &self.mem {
            Mem::Own(v) => Some(v),
            Mem::Shared(a) => Some(a),
            Mem::None => self.view.get().map(|a| a.as_slice()),
        }
    }

    fn len(&self) -> usize {
        self.held().map_or(self.len as usize, <[Posting]>::len)
    }

    /// The run's entries: borrowed when in memory, read from the store otherwise.
    fn load(&self, store: &Store) -> Result<Cow<'_, [Posting]>> {
        match self.held() {
            Some(v) => Ok(Cow::Borrowed(v)),
            None => Ok(Cow::Owned(Self::read(store, self.blob, self.kind, self.len as usize)?)),
        }
    }

    /// The run's entries for a reader, shared. `query`: a query asks, so the entries of a run
    /// that is the term's own are copied this once and the copy kept (see `view`); a check
    /// of the index gets a copy of its own and leaves nothing behind. `keep`: a blob decoded
    /// for the reader is kept for the next one.
    fn shared(&self, store: &Store, query: bool, keep: bool) -> Result<Arc<Vec<Posting>>> {
        match &self.mem {
            Mem::Shared(a) => Ok(a.clone()),
            Mem::Own(v) if query => Ok(self.view.get_or_init(|| Arc::new(v.clone())).clone()),
            Mem::Own(v) => Ok(Arc::new(v.clone())),
            Mem::None => {
                if let Some(a) = self.view.get() {
                    return Ok(a.clone());
                }
                let a = Arc::new(Self::read(store, self.blob, self.kind, self.len as usize)?);
                if keep {
                    let _ = self.view.set(a.clone());
                }
                Ok(a)
            }
        }
    }

    /// The entries in memory as queries share them, made so without a copy; None if the run
    /// is not in memory.
    fn share(&mut self) -> Option<Arc<Vec<Posting>>> {
        self.adopt_view();
        if let Mem::Own(v) = &mut self.mem {
            self.mem = Mem::Shared(Arc::new(std::mem::take(v)));
        }
        match &self.mem {
            Mem::Shared(a) => Some(a.clone()),
            _ => None,
        }
    }

    /// What queries hold of the run becomes the run's entries: the same postings, and from
    /// here on the queries read what a change leaves.
    fn adopt_view(&mut self) {
        if let Some(a) = self.view.take() {
            self.mem = Mem::Shared(a);
        }
    }

    /// The directory of the run's blob, which is in blocks.
    fn directory(&self, store: &Store) -> Result<Arc<Blocks>> {
        if let Some(b) = self.blocks.get() {
            return Ok(b.clone());
        }
        let b = Arc::new(Blocks::open(store, self.blob, self.len as usize)?);
        let _ = self.blocks.set(b.clone());
        Ok(b)
    }

    /// Read a run of `n` entries. A raw run is read straight into posting structs (their
    /// layout is the run's byte layout on little-endian machines; the generic decoder covers
    /// the rest).
    fn read(store: &Store, blob: BlobRef, kind: u8, n: usize) -> Result<Vec<Posting>> {
        if blob.is_none() {
            return Ok(Vec::new());
        }
        let corrupt = |why: String| Error::Corrupt("postings".into(), why);
        match kind {
            RAW => {
                if blob.len as usize % POSTING_BYTES != 0 {
                    return Err(corrupt(format!("run of {} bytes", blob.len)));
                }
                if cfg!(target_endian = "little") {
                    let mut v = vec![Posting::default(); blob.len as usize / POSTING_BYTES];
                    // SAFETY: Posting is Pod (12 plain bytes, no padding); the slice covers exactly the vector
                    let bytes = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, v.len() * POSTING_BYTES) };
                    store.read_blob_to(blob, bytes)?;
                    Ok(v)
                } else {
                    Ok(decode_run(&store.read_blob(blob)?))
                }
            }
            PACKED => unpack(&store.read_blob(blob)?, n).ok_or_else(|| corrupt(format!("a packed run of {n} postings in {} bytes does not decode", blob.len))),
            BLOCKED => unpack_blocks(&store.read_blob(blob)?, n).ok_or_else(|| corrupt(format!("a run of {n} postings in blocks ({} bytes) does not decode", blob.len))),
            other => Err(corrupt(format!("run of unknown kind {other}"))),
        }
    }

    /// Bring the run into memory for a change.
    fn mem(&mut self, store: &Store) -> Result<&mut Vec<Posting>> {
        self.adopt_view();
        if let Mem::None = self.mem {
            self.mem = Mem::Own(Self::read(store, self.blob, self.kind, self.len as usize)?);
        }
        self.dirty = true;
        Ok(match &mut self.mem {
            Mem::Own(v) => v,
            Mem::Shared(a) => Arc::make_mut(a),
            Mem::None => unreachable!("just read"),
        })
    }

    /// New entries for the run. `shared`: queries ask for the term, so the entries are
    /// shared with them from the start (a run that was shared stays so).
    fn replace(&mut self, v: Vec<Posting>, shared: bool) {
        let shared = shared || matches!(self.mem, Mem::Shared(_)) || self.view.get().is_some();
        self.view = OnceLock::new();
        self.mem = if shared { Mem::Shared(Arc::new(v)) } else { Mem::Own(v) };
        self.dirty = true;
    }

    /// Write the run if it changed: packed (in blocks when it is long) or raw, or nowhere
    /// when it is short enough for the row (`inline`) or empty. The entries stay in memory.
    /// `hot`: queries ask for the term, so the directory of a run in blocks is kept at hand.
    fn flush(&mut self, cp: &mut Checkpoint<'_>, kind: u8, inline: bool, hot: bool) -> Result<()> {
        if self.dirty {
            self.adopt_view();
            let v: &[Posting] = match &self.mem {
                Mem::Own(v) => v,
                Mem::Shared(a) => a,
                Mem::None => unreachable!("a dirty run is in memory"),
            };
            let kind = if kind == PACKED && v.len() > BLOCKED_MIN { BLOCKED } else { kind };
            let mut blocks = OnceLock::new();
            let new = if v.is_empty() || (inline && v.len() <= INLINE) {
                BlobRef::NONE
            } else if kind == BLOCKED {
                let packed = pack_blocks(v);
                let blob = cp.blob_paged(&packed)?;
                if hot {
                    // the first query after the checkpoint need not read the directory
                    let head = BLOCKED_HEAD + v.len().div_ceil(BLOCK) * 8;
                    blocks = OnceLock::from(Arc::new(Blocks::parse(blob, v.len(), &packed[..head])?));
                }
                blob
            } else if kind == PACKED {
                cp.blob(&pack(v))?
            } else {
                cp.blob(&encode_run(v))?
            };
            cp.release_blob(self.blob);
            self.blob = new;
            self.kind = kind;
            self.len = v.len() as u32;
            self.dirty = false;
            self.blocks = blocks;
        }
        Ok(())
    }

    fn resident_bytes(&self) -> usize {
        let own = match &self.mem {
            Mem::Own(v) => v.capacity(),
            Mem::Shared(a) => a.capacity(),
            Mem::None => 0,
        };
        (own + self.view.get().map_or(0, |a| a.capacity())) * POSTING_BYTES + self.blocks.get().map_or(0, |b| b.resident_bytes())
    }
}

/// One term's postings while it is in memory: changed since the last checkpoint, or being
/// built.
///
/// The base run changes only when the delta is merged into it. An insert goes to the delta;
/// so does a delete, as a tombstone that hides the base's posting of that slot until the
/// next merge drops both (E9; before, a delete loaded the base and marked the posting in
/// place, and the whole base was written again at the next checkpoint).
pub struct Postings {
    /// Sorted by slot. A posting with frequency 0 was deleted in place before E9.
    base: Run,
    /// Sorted by slot: postings inserted since the last merge, and tombstones (frequency 0).
    /// An entry here hides the base's entry of the same slot.
    delta: Run,
    /// Postings a search sees.
    live: u32,
    /// For each frequency (the last entry for every frequency from `FRONT - 1` up), the
    /// shortest chunk among the live postings with it (u32::MAX if none): the frontier the
    /// term's weight bound is taken over. Exact after a merge; deletes leave it loose.
    frontier: [u32; FRONT],
    max_tf: u32,
    /// Document frequency by scope, sorted by scope; a blob at rest.
    df: Vec<(u32, u32)>,
    df_blob: BlobRef,
    df_dirty: bool,
    /// A query asked for the term (now, or before it was changed): the next checkpoint hands
    /// what is decoded of it on to the queries after it (`at_rest`).
    hot: AtomicBool,
}

impl Default for Postings {
    fn default() -> Self {
        Postings { base: Run::default(), delta: Run::default(), live: 0, frontier: [u32::MAX; FRONT], max_tf: 0, df: Vec::new(), df_blob: BlobRef::NONE, df_dirty: false, hot: AtomicBool::new(false) }
    }
}

/// The row of a term without postings.
pub const EMPTY_ROW: [u32; META_ROW] = {
    let mut row = [0u32; META_ROW];
    row[META_ROW - 1] = ROW_V2 | ROW_INLINE;
    row
};

/// Whether the row holds the term's postings itself.
#[inline]
pub fn row_is_inline(row: &[u32]) -> bool {
    let tag = row[ROW_FRONT + FRONT];
    tag & ROW_V2 != 0 && tag & ROW_INLINE != 0
}

/// How many postings the row holds itself (they take three words each, from the first word
/// on), or None for a row that names runs.
#[inline]
pub fn row_inline_len(row: &[u32]) -> Option<usize> {
    row_is_inline(row).then(|| ((row[ROW_FRONT + FRONT] & 0xFF) as usize).min(INLINE))
}

/// Rows for the tests of what keeps them (`termrows`).
#[cfg(test)]
pub mod test_rows {
    use super::*;

    /// A row with `postings` postings in it (up to `INLINE`), or one that names runs.
    pub fn row(postings: usize, seed: u32) -> [u32; META_ROW] {
        let mut row = [0u32; META_ROW];
        if postings <= INLINE {
            let v: Vec<Posting> = (0..postings as u32).map(|i| Posting { slot: seed.wrapping_mul(31).wrapping_add(i * 7), tf: 1 + (seed as u16 ^ i as u16) % 9, len: 100 + i as u16, scope: seed % 3 }).collect();
            write_inline(&mut row, &v);
        } else {
            for (i, w) in row.iter_mut().enumerate() {
                *w = seed.wrapping_mul(2654435761).wrapping_add(i as u32);
            }
            row[META_ROW - 1] = ROW_V2 | (PACKED as u32) << 16 | 7;
        }
        row
    }
}

/// The postings a row holds itself.
fn row_inline(row: &[u32]) -> Vec<Posting> {
    let mut v = Vec::new();
    read_inline(row, &mut v);
    v
}

fn read_inline(row: &[u32], out: &mut Vec<Posting>) {
    let n = (row[ROW_FRONT + FRONT] & 0xFF) as usize;
    out.clear();
    out.extend((0..n.min(INLINE)).map(|i| Posting { slot: row[3 * i], tf: row[3 * i + 1] as u16, len: (row[3 * i + 1] >> 16) as u16, scope: row[3 * i + 2] }));
}

fn write_inline(row: &mut [u32], v: &[Posting]) {
    debug_assert!(v.len() <= INLINE && v.iter().all(|p| p.tf > 0));
    row.fill(0);
    for (i, p) in v.iter().enumerate() {
        row[3 * i] = p.slot;
        row[3 * i + 1] = p.tf as u32 | (p.len as u32) << 16;
        row[3 * i + 2] = p.scope;
    }
    row[ROW_FRONT + FRONT] = ROW_V2 | ROW_INLINE | v.len() as u32;
}

/// Apply a commit's changes (as for `Postings::apply`) to a term whose postings are in its
/// row, which most terms' are. The row is rewritten in place and nothing else is touched;
/// only when the term outgrows the row is it returned as a term to keep open, its postings
/// in the delta. `scratch` is working space.
pub fn apply_inline(row: &mut [u32], changes: &[Posting], scratch: &mut Vec<Posting>) -> Option<Postings> {
    debug_assert!(row_is_inline(row));
    read_inline(row, scratch);
    for p in changes {
        match (scratch.binary_search_by_key(&p.slot, |q| q.slot), p.tf > 0) {
            (Ok(i), true) => scratch[i] = *p,
            (Err(i), true) => scratch.insert(i, *p),
            (Ok(i), false) => {
                scratch.remove(i);
            }
            (Err(_), false) => {}
        }
    }
    if scratch.len() <= INLINE {
        write_inline(row, scratch);
        return None;
    }
    let (frontier, max_tf, df) = stats_of(scratch);
    let mut delta = Run::default();
    delta.replace(scratch.clone(), false);
    Some(Postings { base: Run::default(), live: scratch.len() as u32, delta, frontier, max_tf, df, df_blob: BlobRef::NONE, df_dirty: true, hot: AtomicBool::new(false) })
}

/// The frontier, largest frequency and document frequencies of a few postings.
fn stats_of(v: &[Posting]) -> ([u32; FRONT], u32, Vec<(u32, u32)>) {
    let mut frontier = [u32::MAX; FRONT];
    let mut max_tf = 0;
    let mut df: Vec<(u32, u32)> = Vec::new();
    for p in v.iter().filter(|p| p.tf > 0) {
        Postings::note(&mut frontier, &mut max_tf, p.tf as u32, p.len as u32);
        match df.binary_search_by_key(&p.scope, |d| d.0) {
            Ok(i) => df[i].1 += 1,
            Err(i) => df.insert(i, (p.scope, 1)),
        }
    }
    (frontier, max_tf, df)
}

impl Postings {
    /// The document frequencies a row records: inline pairs, or its blob.
    fn row_df(store: &Store, row: &[u32]) -> Result<Vec<(u32, u32)>> {
        let df_blob = BlobRef::from_words(&row[11..15]);
        if !df_blob.is_none() {
            return Ok(decode_df(&store.read_blob(df_blob)?));
        }
        Ok((0..DF_INLINE).map(|i| (row[15 + 2 * i], row[16 + 2 * i])).filter(|&(sc, _)| sc != u32::MAX).collect())
    }

    /// (how the base is written, live postings) of a row that holds its runs in blobs.
    fn row_runs(row: &[u32]) -> (u8, u32) {
        let tag = row[ROW_FRONT + FRONT];
        if tag & ROW_V2 != 0 {
            ((tag >> 16) as u8, row[5])
        } else {
            // before E9: raw runs, and the count of postings deleted in place
            (RAW, row[4].saturating_sub(row[5]) + row[10])
        }
    }

    /// The term as its row records it, with its df read from the store.
    pub fn from_row(store: &Store, row: &[u32]) -> Result<Self> {
        debug_assert_eq!(row.len(), META_ROW);
        let tag = row[ROW_FRONT + FRONT];
        if row_is_inline(row) {
            let v = row_inline(row);
            let (frontier, max_tf, df) = stats_of(&v);
            return Ok(Postings { live: v.len() as u32, base: Run::inline(v), delta: Run::default(), frontier, max_tf, df, df_blob: BlobRef::NONE, df_dirty: false, hot: AtomicBool::new(false) });
        }
        let (kind, live) = Self::row_runs(row);
        let mut frontier = [u32::MAX; FRONT];
        frontier.copy_from_slice(&row[ROW_FRONT..ROW_FRONT + FRONT]);
        Ok(Postings {
            base: Run::at(BlobRef::from_words(&row[0..4]), row[4], kind),
            delta: Run::at(BlobRef::from_words(&row[6..10]), row[10], RAW),
            live,
            frontier,
            max_tf: tag & 0xFFFF,
            df: Self::row_df(store, row)?,
            df_blob: BlobRef::from_words(&row[11..15]),
            df_dirty: false,
            hot: AtomicBool::new(false),
        })
    }

    /// Write the term's row; only after `flush`.
    pub fn to_row(&self, row: &mut [u32]) {
        debug_assert!(!self.is_dirty(), "the row is taken after flush");
        debug_assert_eq!(row.len(), META_ROW);
        row.fill(0);
        if self.base.blob.is_none() && self.delta.blob.is_none() && self.delta.len() == 0 && self.base.len() <= INLINE {
            // the postings themselves; their statistics are computed when the row is read
            write_inline(row, self.base.held().unwrap_or(&[]));
            return;
        }
        self.base.blob.to_words(&mut row[0..4]);
        row[4] = self.base.len;
        row[5] = self.live;
        self.delta.blob.to_words(&mut row[6..10]);
        row[10] = self.delta.len;
        self.df_blob.to_words(&mut row[11..15]);
        for i in 0..DF_INLINE {
            let (sc, df) = if self.df_blob.is_none() { self.df.get(i).copied().unwrap_or((u32::MAX, 0)) } else { (u32::MAX, 0) };
            row[15 + 2 * i] = sc;
            row[16 + 2 * i] = df;
        }
        row[ROW_FRONT..ROW_FRONT + FRONT].copy_from_slice(&self.frontier);
        row[ROW_FRONT + FRONT] = ROW_V2 | (self.base.kind as u32) << 16 | self.max_tf.min(MAX_TF);
    }

    /// What a row says without reading anything else: (live postings, bytes of its blobs).
    pub fn row_summary(row: &[u32]) -> (u32, u64) {
        let tag = row[ROW_FRONT + FRONT];
        if tag & ROW_V2 != 0 && tag & ROW_INLINE != 0 {
            return (tag & 0xFF, 0);
        }
        (Self::row_runs(row).1, row[2] as u64 + row[8] as u64 + row[13] as u64)
    }

    /// Give the term's runs back to the store (its index is being dropped).
    pub fn release(&self, cp: &mut Checkpoint<'_>) {
        cp.release_blob(self.base.blob);
        cp.release_blob(self.delta.blob);
        cp.release_blob(self.df_blob);
    }

    pub fn is_dirty(&self) -> bool {
        self.base.dirty || self.delta.dirty || self.df_dirty
    }

    /// Write what changed. A term of few entries becomes one run (and one of very few lives in
    /// its row); a larger one keeps its delta beside the base until a merge is due.
    pub fn flush(&mut self, store: &Store, cp: &mut Checkpoint<'_>) -> Result<()> {
        if self.delta.len() > 0 && self.base.len() + self.delta.len() <= SMALL {
            self.merge(store)?;
        }
        if !self.base.dirty && self.base.kind == RAW && self.delta.len() == 0 && !self.base.blob.is_none() && self.base.len() <= INLINE {
            // a short run still in a blob of its own moves into the row
            self.base.mem(store)?.retain(|p| p.tf > 0);
        }
        let hot = self.hot.load(Relaxed);
        self.base.flush(cp, PACKED, true, hot)?;
        self.delta.flush(cp, RAW, false, hot)?;
        let in_row = self.base.blob.is_none() && self.delta.blob.is_none();
        if self.df_dirty || (in_row && !self.df_blob.is_none()) {
            // few scopes fit in the row; more go to a blob of their own. A term whose
            // postings are in its row has its df computed from them.
            self.df.retain(|d| d.1 > 0);
            let new = if self.df.len() <= DF_INLINE || in_row { BlobRef::NONE } else { cp.blob(&encode_df(&self.df))? };
            cp.release_blob(self.df_blob);
            self.df_blob = new;
            self.df_dirty = false;
        }
        Ok(())
    }

    pub fn resident_bytes(&self) -> usize {
        self.base.resident_bytes() + self.delta.resident_bytes() + self.df.capacity() * 8 + 96
    }

    /// Live postings.
    pub fn len(&self) -> usize {
        self.live as usize
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Document frequency in `scope`.
    #[cfg(test)]
    pub fn df(&self, scope: u32) -> u32 {
        self.df.binary_search_by_key(&scope, |p| p.0).map_or(0, |i| self.df[i].1)
    }

    fn bump_df(&mut self, scope: u32, by: i32) {
        self.df_dirty = true;
        match self.df.binary_search_by_key(&scope, |p| p.0) {
            Ok(i) => self.df[i].1 = (self.df[i].1 as i64 + by as i64).max(0) as u32,
            Err(i) => self.df.insert(i, (scope, by.max(0) as u32)),
        }
    }

    /// The runs for reading: the entries in memory are shared, not copied, and a base run in
    /// blocks is left in the file when `lazy` (a memory budget) and read block by block as
    /// the reader needs it. `query`: a query asks, so what is decoded for it is kept in the
    /// term for the next one (the whole base only without a budget) and the term is marked as
    /// one that queries ask for; a check of the whole index (`query` false) leaves no trace.
    ///
    /// Before E12 every query of a changed term decoded the base, copied it and marked in the
    /// copy what the delta replaces: a query that came after a commit paid for every posting
    /// of its common terms before it read one.
    pub fn load(&self, store: &Store, lazy: bool, query: bool) -> Result<Loaded> {
        if query {
            self.hot.store(true, Relaxed);
        }
        let delta = self.delta.shared(store, query, query)?;
        let base = if lazy && self.base.held().is_none() && self.base.kind == BLOCKED && !self.base.blob.is_none() {
            Base::Blocks(self.base.directory(store)?)
        } else {
            Base::Whole(self.base.shared(store, query, query && !lazy)?)
        };
        Ok(Loaded::new(base, delta, self.len(), self.frontier, self.max_tf, self.df.clone()))
    }

    /// The runs for a query straight from a term's row, without building the term (see `load`
    /// for `lazy`).
    pub fn load_row(store: &Store, row: &[u32], lazy: bool) -> Result<Loaded> {
        debug_assert_eq!(row.len(), META_ROW);
        let tag = row[ROW_FRONT + FRONT];
        if tag & ROW_V2 != 0 && tag & ROW_INLINE != 0 {
            let base = row_inline(row);
            let (frontier, max_tf, df) = stats_of(&base);
            let live = base.len();
            return Ok(Loaded::new(Base::Whole(Arc::new(base)), Arc::default(), live, frontier, max_tf, df));
        }
        let (kind, live) = Self::row_runs(row);
        let blob = BlobRef::from_words(&row[0..4]);
        let delta = Arc::new(Run::read(store, BlobRef::from_words(&row[6..10]), RAW, row[10] as usize)?);
        let base = if lazy && kind == BLOCKED && !blob.is_none() {
            Base::Blocks(Arc::new(Blocks::open(store, blob, row[4] as usize)?))
        } else {
            Base::Whole(Arc::new(Run::read(store, blob, kind, row[4] as usize)?))
        };
        let df = Self::row_df(store, row)?;
        let mut frontier = [u32::MAX; FRONT];
        frontier.copy_from_slice(&row[ROW_FRONT..ROW_FRONT + FRONT]);
        Ok(Loaded::new(base, delta, live as usize, frontier, tag & 0xFFFF, df))
    }

    /// The term is being opened for a change and `l` is what queries held of it at rest: take
    /// its decoded runs over, so the queries that come after the change need not decode them
    /// again. The whole base only without a budget (`keep`).
    pub fn adopt(&mut self, l: &Loaded, keep: bool) {
        match &l.base {
            Base::Whole(v) if keep && !self.base.blob.is_none() && matches!(self.base.mem, Mem::None) && v.len() == self.base.len as usize => {
                self.base.mem = Mem::Shared(v.clone());
            }
            Base::Blocks(b) if b.blob == self.base.blob => {
                let _ = self.base.blocks.set(b.clone());
            }
            _ => {}
        }
        if !self.delta.blob.is_none() && matches!(self.delta.mem, Mem::None) && l.delta.len() == self.delta.len as usize {
            self.delta.mem = Mem::Shared(l.delta.clone());
        }
        self.hot.store(true, Relaxed);
    }

    /// A query asked for the term before it was changed.
    pub fn set_hot(&mut self) {
        self.hot.store(true, Relaxed);
    }

    /// After `flush`, for a term queries ask for: the runs as `load_row` would read them from
    /// the row just written, made of what is in memory. None when that takes a read, or when
    /// no query asked for the term since it was opened. `lazy` as for `load`.
    pub fn at_rest(&mut self, lazy: bool) -> Option<Loaded> {
        debug_assert!(!self.is_dirty(), "after flush");
        if !self.hot.load(Relaxed) || (self.base.blob.is_none() && self.delta.blob.is_none()) {
            // a term in its row is read from the row
            return None;
        }
        let delta = if self.delta.blob.is_none() { Arc::default() } else { self.delta.share()? };
        let base = if self.base.blob.is_none() {
            Base::Whole(Arc::default())
        } else if lazy && self.base.kind == BLOCKED {
            Base::Blocks(self.base.blocks.get()?.clone())
        } else {
            Base::Whole(self.base.share()?)
        };
        Some(Loaded::new(base, delta, self.len(), self.frontier, self.max_tf.min(MAX_TF), self.df.clone()))
    }

    /// Apply a commit's changes to the term, in the order the commit made them: a posting
    /// (frequency above 0) is inserted and counted in its scope's df; an entry with frequency
    /// 0 deletes the slot's posting, which the caller knows to exist, from its scope's df.
    pub fn apply(&mut self, store: &Store, changes: &[Posting]) -> Result<()> {
        let delta = self.delta.mem(store)?;
        // the usual case: new chunks in new slots, above everything the delta holds
        let in_order = changes.windows(2).all(|w| w[0].slot < w[1].slot) && delta.last().is_none_or(|l| changes.first().is_none_or(|f| f.slot > l.slot));
        if in_order {
            delta.extend_from_slice(changes);
        } else {
            for p in changes {
                match delta.binary_search_by_key(&p.slot, |q| q.slot) {
                    Ok(i) => delta[i] = *p,
                    Err(i) => delta.insert(i, *p),
                }
            }
        }
        let n_delta = delta.len();
        for p in changes {
            if p.tf > 0 {
                Self::note(&mut self.frontier, &mut self.max_tf, p.tf as u32, p.len as u32);
                self.live += 1;
                self.bump_df(p.scope, 1);
            } else {
                self.live = self.live.saturating_sub(1);
                self.bump_df(p.scope, -1);
            }
        }
        if n_delta > DELTA_MIN.max(self.base.len() / 8) {
            self.merge(store)?;
        }
        Ok(())
    }

    /// Insert one posting.
    #[cfg(test)]
    pub fn insert(&mut self, store: &Store, p: Posting) -> Result<()> {
        debug_assert!(p.tf > 0);
        self.apply(store, &[p])
    }

    /// Delete the posting of `slot`, which is in `scope`.
    #[cfg(test)]
    pub fn remove(&mut self, store: &Store, slot: u32, scope: u32) -> Result<()> {
        self.apply(store, &[Posting { slot, tf: 0, len: 0, scope }])
    }

    /// Merge the delta into the base, dropping tombstones and what they hide, and recompute
    /// the bounds.
    fn merge(&mut self, store: &Store) -> Result<()> {
        let _p = crate::prof::span(crate::prof::P::Merge);
        let base = self.base.load(store)?;
        let delta = self.delta.load(store)?;
        let mut out = Vec::with_capacity(self.live as usize);
        let (mut i, mut j) = (0, 0);
        let mut frontier = [u32::MAX; FRONT];
        let mut max_tf = 0;
        let mut push = |p: Posting, out: &mut Vec<Posting>| {
            if p.tf > 0 {
                Self::note(&mut frontier, &mut max_tf, p.tf as u32, p.len as u32);
                out.push(p);
            }
        };
        while i < base.len() || j < delta.len() {
            let take_delta = match (base.get(i), delta.get(j)) {
                (Some(b), Some(d)) => match d.slot.cmp(&b.slot) {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => {
                        // the delta's entry stands for the slot
                        i += 1;
                        true
                    }
                },
                (None, Some(_)) => true,
                _ => false,
            };
            if take_delta {
                push(delta[j], &mut out);
                j += 1;
            } else {
                push(base[i], &mut out);
                i += 1;
            }
        }
        drop((base, delta));
        self.live = out.len() as u32;
        let hot = self.hot.load(Relaxed);
        self.base.replace(out, hot);
        self.delta.replace(Vec::new(), hot);
        self.frontier = frontier;
        self.max_tf = max_tf;
        Ok(())
    }

    fn note(frontier: &mut [u32; FRONT], max_tf: &mut u32, tf: u32, len: u32) {
        let i = (tf as usize).min(FRONT - 1);
        frontier[i] = frontier[i].min(len);
        *max_tf = (*max_tf).max(tf);
    }

    /// Every live posting in slot order, read whole and (`lazy`) block by block: both must
    /// agree.
    #[cfg(test)]
    pub fn iter(&self, store: &Store) -> Vec<Posting> {
        // whole, in blocks, and in blocks as a query reads it; none of these keeps the whole
        // base in the term, so the next call reads the blocks again
        let mut all = [(false, false), (true, false), (true, true)].map(|(lazy, query)| {
            let mut out = Vec::new();
            self.load(store, lazy, query).unwrap().walk(store, |p| out.push(p)).unwrap();
            out.sort_by_key(|p| p.slot);
            out
        });
        for other in &all[1..] {
            assert_eq!(&all[0], other, "a walk in blocks, or of what a query kept, differs from a walk of the whole run");
        }
        std::mem::take(&mut all[0])
    }

    #[cfg(test)]
    pub fn tf(&self, store: &Store, slot: u32) -> Option<u32> {
        let whole = self.load(store, false, false).unwrap().get(store, slot).unwrap();
        assert_eq!(self.load(store, true, true).unwrap().get(store, slot).unwrap(), whole);
        whole.map(|p| p.tf as u32)
    }
}

/// A term's base run as a query holds it: decoded whole, or (a long run packed in blocks,
/// under a memory budget) with only its directory in memory. Either is shared with the term
/// and with the other queries that hold it.
pub enum Base {
    /// Sorted by slot, as the run is written: an entry the delta stands for is still here
    /// (`Loaded::overlap`), and an entry with frequency 0 was deleted in place before E9.
    Whole(Arc<Vec<Posting>>),
    Blocks(Arc<Blocks>),
}

/// A term's runs and statistics as a query sees them. An entry of the delta, posting or
/// tombstone (frequency 0), stands for its slot whatever the base holds for it.
pub struct Loaded {
    base: Base,
    delta: Arc<Vec<Posting>>,
    /// The delta's entries up to the base's last slot: only these can stand for a slot the
    /// base holds too. New chunks take new slots, so most often there are none.
    overlap: usize,
    live: usize,
    frontier: [u32; FRONT],
    max_tf: u32,
    /// Document frequency by scope, sorted by scope.
    pub df: Vec<(u32, u32)>,
}

impl Loaded {
    fn new(base: Base, delta: Arc<Vec<Posting>>, live: usize, frontier: [u32; FRONT], max_tf: u32, df: Vec<(u32, u32)>) -> Self {
        let last = match &base {
            Base::Whole(v) => v.last().map(|p| p.slot),
            Base::Blocks(b) => b.dir.last().map(|d| d.0),
        };
        let overlap = last.map_or(0, |last| delta.partition_point(|p| p.slot <= last));
        Loaded { base, delta, overlap, live, frontier, max_tf, df }
    }

    /// Live postings.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Entries of both runs: what walking the term reads.
    pub fn entries(&self) -> usize {
        self.delta.len()
            + match &self.base {
                Base::Whole(v) => v.len(),
                Base::Blocks(b) => b.n,
            }
    }

    /// Call `f` with every live posting: the base's in slot order, then the delta's.
    pub fn walk(&self, store: &Store, mut f: impl FnMut(Posting)) -> Result<()> {
        // the entries of the delta that can stand for a slot of the base
        let over = &self.delta[..self.overlap];
        match &self.base {
            Base::Whole(v) => {
                let mut live = |run: &[Posting]| {
                    for p in run {
                        if p.tf > 0 {
                            f(*p);
                        }
                    }
                };
                if over.len() * 16 < v.len() {
                    // few: the base in stretches between them
                    let mut from = 0;
                    for d in over {
                        let to = from + v[from..].partition_point(|p| p.slot < d.slot);
                        live(&v[from..to]);
                        from = to + v.get(to).is_some_and(|p| p.slot == d.slot) as usize;
                    }
                    live(&v[from..]);
                } else {
                    let mut d = 0;
                    for p in v.iter() {
                        while d < over.len() && over[d].slot < p.slot {
                            d += 1;
                        }
                        if d < over.len() && over[d].slot == p.slot {
                            continue;
                        }
                        if p.tf > 0 {
                            f(*p);
                        }
                    }
                }
            }
            Base::Blocks(blocks) => {
                let (mut bytes, mut block) = (Vec::new(), Vec::with_capacity(BLOCK));
                let mut d = 0;
                for b in 0..blocks.blocks() {
                    blocks.read(store, b, &mut bytes, &mut block)?;
                    for p in &block {
                        // an entry of the delta stands for this slot
                        while d < over.len() && over[d].slot < p.slot {
                            d += 1;
                        }
                        if d < over.len() && over[d].slot == p.slot {
                            continue;
                        }
                        f(*p);
                    }
                }
            }
        }
        for p in self.delta.iter() {
            if p.tf > 0 {
                f(*p);
            }
        }
        Ok(())
    }

    /// A reader for looking up single slots; it keeps the block it decoded last, so lookups
    /// in slot order decode each block once.
    pub fn reader(&self) -> Reader<'_> {
        Reader { l: self, at: usize::MAX, block: Vec::new(), bytes: Vec::new() }
    }

    /// The slot's posting, if it holds the term.
    #[cfg(test)]
    pub fn get(&self, store: &Store, slot: u32) -> Result<Option<Posting>> {
        self.reader().get(store, slot)
    }

    pub fn df(&self, scope: u32) -> u32 {
        self.df.binary_search_by_key(&scope, |p| p.0).map_or(0, |i| self.df[i].1)
    }

    /// The largest idf of the term over the scopes it occurs in.
    pub fn idf_max(&self, stats: &[ScopeStats]) -> f64 {
        self.df.iter().filter(|&&(sc, df)| df > 0 && (sc as usize) < stats.len()).map(|&(sc, df)| stats[sc as usize].idf(df)).fold(0.0, f64::max)
    }

    /// The largest BM25 weight any live posting of the term can have at idf `idf` and
    /// average length `avg`.
    pub fn bound(&self, idf: f64, avg: f64) -> f64 {
        self.frontier
            .iter()
            .enumerate()
            .filter(|(_, &len)| len != u32::MAX)
            .map(|(i, &len)| weight(idf, if i < FRONT - 1 { i as u32 } else { self.max_tf }, len, avg))
            .fold(0.0, f64::max)
    }

    pub fn resident_bytes(&self) -> usize {
        let base = match &self.base {
            Base::Whole(v) => v.capacity() * POSTING_BYTES,
            Base::Blocks(b) => b.resident_bytes(),
        };
        base + self.delta.capacity() * POSTING_BYTES + self.df.capacity() * 8 + 96
    }
}

/// Looks up single slots of a term (see `Loaded::reader`).
pub struct Reader<'a> {
    l: &'a Loaded,
    /// The block in `block`, or usize::MAX.
    at: usize,
    block: Vec<Posting>,
    bytes: Vec<u8>,
}

impl Reader<'_> {
    /// The slot's posting, if it holds the term.
    pub fn get(&mut self, store: &Store, slot: u32) -> Result<Option<Posting>> {
        let delta = &self.l.delta;
        if let Ok(i) = delta.binary_search_by_key(&slot, |p| p.slot) {
            return Ok((delta[i].tf > 0).then_some(delta[i]));
        }
        match &self.l.base {
            Base::Whole(v) => Ok(match v.binary_search_by_key(&slot, |p| p.slot) {
                Ok(i) if v[i].tf > 0 => Some(v[i]),
                _ => None,
            }),
            Base::Blocks(blocks) => {
                // the first block whose last slot is not below the slot
                let b = blocks.dir.partition_point(|d| d.0 < slot);
                if b == blocks.blocks() {
                    return Ok(None);
                }
                if b != self.at {
                    self.at = usize::MAX;
                    blocks.read(store, b, &mut self.bytes, &mut self.block)?;
                    self.at = b;
                }
                Ok(self.block.binary_search_by_key(&slot, |p| p.slot).ok().map(|i| self.block[i]))
            }
        }
    }
}

/// What a search needs to know beyond the postings.
pub struct Index<'a> {
    /// Where the runs in blocks are read from.
    pub store: &'a Store,
    pub stats: &'a [ScopeStats],
    /// The chunk id of a slot, for breaking ties.
    pub id: &'a dyn Fn(u32) -> String,
}

/// How a search went, for the plan.
#[derive(Clone, Copy, Debug, Default)]
pub struct LexStats {
    /// Live postings of the query terms found in the index.
    pub postings: usize,
    /// Postings read while walking lists, and single postings looked up for survivors.
    pub walked: usize,
    pub lookups: usize,
    /// Chunks followed after the walking phase.
    pub survivors: usize,
    /// Chunks that received a partial score.
    pub candidates: usize,
    /// Chunks whose exact score was computed.
    pub scored: usize,
    /// Query terms that exist in the index.
    pub matched_terms: usize,
    /// The largest score any chunk could reach for this query (sum of the term bounds).
    pub bound: f64,
    /// "taat", "filter-first", "no terms" or "k = 0".
    pub method: &'static str,
}

/// The query terms in query order (the summation order): term id and runs.
pub type Terms = [(u32, std::sync::Arc<Loaded>)];

struct QueryTerm<'b> {
    postings: &'b Loaded,
    /// Position in the query's term list: the summation order.
    pos: usize,
    bound: f64,
}

/// Decreasing score, then increasing chunk id.
pub fn by_score_then_id(id: &dyn Fn(u32) -> String, a: (u32, f64), b: (u32, f64)) -> Ordering {
    b.1.total_cmp(&a.1).then_with(|| id(a.0).cmp(&id(b.0)))
}

struct Scorer<'a, 'c> {
    ix: &'c Index<'a>,
    terms: &'c Terms,
    readers: Vec<Reader<'c>>,
    idf: Vec<Vec<f64>>,
}

impl<'a, 'c> Scorer<'a, 'c> {
    fn new(ix: &'c Index<'a>, terms: &'c Terms) -> Self {
        Scorer { ix, terms, readers: terms.iter().map(|t| t.1.reader()).collect(), idf: vec![vec![f64::NAN; ix.stats.len()]; terms.len()] }
    }

    fn idf(&mut self, j: usize, scope: usize) -> f64 {
        if self.idf[j][scope].is_nan() {
            self.idf[j][scope] = self.ix.stats[scope].idf(self.terms[j].1.df(scope as u32));
        }
        self.idf[j][scope]
    }

    /// The weight of term `j` for posting `p`.
    fn weight(&mut self, j: usize, p: Posting) -> f64 {
        let scope = p.scope as usize;
        let avg = self.ix.stats[scope].avg_len();
        weight(self.idf(j, scope), p.tf as u32, p.len as u32, avg)
    }

    /// Term `j`'s posting for `slot`, if the chunk holds the term.
    fn get(&mut self, j: usize, slot: u32) -> Result<Option<Posting>> {
        self.readers[j].get(self.ix.store, slot)
    }

    /// The exact score of `slot`: the plain formula, summed in query order; None if the chunk
    /// holds no query term.
    fn exact(&mut self, slot: u32) -> Result<Option<f64>> {
        let mut score = 0.0;
        let mut any = false;
        for j in 0..self.terms.len() {
            if let Some(p) = self.get(j, slot)? {
                any = true;
                score += self.weight(j, p);
            }
        }
        Ok(any.then_some(score))
    }
}

/// The k-th largest accumulated score, kept cheaply during a walk: a min-heap of k (score,
/// slot) entries, each slot at most once. Between refreshes an entry's score may lag behind
/// its accumulator, so the minimum is a lower bound of the true k-th largest; a slot that
/// grows past the minimum is always swapped in, so after `refresh` the set is exactly the top
/// k and the minimum exact.
struct Floor {
    k: usize,
    heap: BinaryHeap<std::cmp::Reverse<(u64, u32)>>, // (score bits, slot); scores are >= 0
    in_heap: Vec<bool>,
    min: f64,
}

impl Floor {
    /// `in_heap`: one flag per slot, all false.
    fn new(k: usize, in_heap: Vec<bool>) -> Self {
        Floor { k, heap: BinaryHeap::new(), in_heap, min: 0.0 }
    }

    /// The flags, all false again.
    fn release(mut self) -> Vec<bool> {
        for r in &self.heap {
            self.in_heap[r.0 .1 as usize] = false;
        }
        self.in_heap
    }

    fn value(&self) -> f64 {
        self.min
    }

    /// `slot`'s accumulator is now `score`.
    #[inline]
    fn update(&mut self, slot: u32, score: f64) {
        if self.k == 0 || self.k == usize::MAX || self.in_heap[slot as usize] {
            return;
        }
        if self.heap.len() < self.k {
            self.heap.push(std::cmp::Reverse((score.to_bits(), slot)));
            self.in_heap[slot as usize] = true;
            if self.heap.len() == self.k {
                self.min = self.heap.peek().map_or(0.0, |r| f64::from_bits(r.0 .0));
            }
        } else if score > self.min {
            if let Some(std::cmp::Reverse((_, old))) = self.heap.pop() {
                self.in_heap[old as usize] = false;
            }
            self.heap.push(std::cmp::Reverse((score.to_bits(), slot)));
            self.in_heap[slot as usize] = true;
            self.min = self.heap.peek().map_or(0.0, |r| f64::from_bits(r.0 .0));
        }
    }

    /// The slots held: the k best so far (fewer while fewer were seen).
    fn slots(&self) -> Vec<u32> {
        self.heap.iter().map(|r| r.0 .1).collect()
    }

    /// Bring every entry up to date with the accumulators.
    fn refresh(&mut self, acc: &[f64]) {
        if self.heap.len() < self.k || self.k == usize::MAX {
            return;
        }
        let entries: Vec<_> = self.heap.drain().map(|r| std::cmp::Reverse((acc[r.0 .1 as usize].to_bits(), r.0 .1))).collect();
        self.heap.extend(entries);
        self.min = self.heap.peek().map_or(0.0, |r| f64::from_bits(r.0 .0));
    }
}

/// The exact top `k` eligible chunks by BM25 over `terms` (ids in query order, which is the
/// summation order), with how the search went.
pub fn topk(ix: &Index, terms: &Terms, allowed: &Bitmap, n_allowed: usize, k: usize) -> Result<(Vec<(u32, f64)>, LexStats)> {
    if k == 0 {
        return Ok((Vec::new(), LexStats { method: "k = 0", ..LexStats::default() }));
    }
    let (mut hits, stats) = candidates(ix, terms, allowed, n_allowed, k, None)?;
    hits.sort_unstable_by(|a, b| by_score_then_id(ix.id, *a, *b));
    hits.truncate(k);
    Ok((hits, stats))
}

/// The BM25 score of `slot` and its rank (1-based) among the eligible chunks, or None if it
/// holds none of the terms.
pub fn rank_of(ix: &Index, terms: &Terms, allowed: &Bitmap, n_allowed: usize, slot: u32) -> Result<Option<(usize, f64)>> {
    let Some(score) = Scorer::new(ix, terms).exact(slot)? else { return Ok(None) };
    let (found, _) = candidates(ix, terms, allowed, n_allowed, usize::MAX, Some(score))?;
    let above = found.iter().filter(|&&(s, sc)| s != slot && by_score_then_id(ix.id, (s, sc), (slot, score)) == Ordering::Less).count();
    Ok(Some((above + 1, score)))
}

/// What a search works in, kept by its thread from one search to the next. A search touches a
/// small share of the per-slot arrays, so putting those entries back is cheaper than new
/// zeroed arrays (E10, the accumulators); and none of it is allocated per search (E12: the
/// rest followed, a megabyte a search of a few hundred thousand chunks).
#[derive(Default)]
struct Scratch {
    /// One accumulator per slot, zero between searches.
    acc: Vec<f64>,
    /// The slots a search touched; empty between searches.
    touched: Vec<u32>,
    /// One flag per slot for `Floor`, false between searches.
    in_heap: Vec<bool>,
}

thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = const { std::cell::RefCell::new(Scratch { acc: Vec::new(), touched: Vec::new(), in_heap: Vec::new() }) };
}

/// The accumulators are kept between searches up to this many bytes a thread.
const ACC_KEEP: usize = 32 << 20;

/// Every eligible chunk that can be among the k best, with its exact score: the chunks whose
/// score is at least the k-th best (or `fixed`), up to a rounding margin.
///
/// Terms are taken in decreasing order of their bound. Each is walked in full, adding to the
/// chunks' accumulators, until the bounds of the terms still to come cannot lift an untouched
/// chunk to the k-th accumulated score. Then only the chunks whose accumulator plus the
/// remaining bounds reaches that score survive, and the remaining terms are looked up for the
/// survivors alone (or walked against a survivor mask when that is cheaper), re-pruning after
/// each. The survivors at the end are scored exactly. Before the survivors are chosen, the k
/// best chunks so far are scored exactly, which raises the threshold close to its final value
/// (E10).
///
/// A term that is only looked up is never read whole when its run is in blocks: the lookups go
/// in slot order and read the blocks the survivors fall in (E10). For a Chinese question these
/// are the single characters, whose runs are most of the postings of the query.
///
/// When the eligible set is small next to the postings, the eligible chunks are scored one by
/// one instead, each abandoned as soon as its partial score plus the remaining bounds falls
/// short ("filter first").
fn candidates(ix: &Index, terms: &Terms, allowed: &Bitmap, n_allowed: usize, k: usize, fixed: Option<f64>) -> Result<(Vec<(u32, f64)>, LexStats)> {
    let avg_max = ix.stats.iter().map(ScopeStats::avg_len).fold(0.0, f64::max);
    let mut qt: Vec<QueryTerm> = terms
        .iter()
        .enumerate()
        .filter(|(_, (_, p))| !p.is_empty())
        .map(|(pos, (_, postings))| QueryTerm { postings, pos, bound: postings.bound(postings.idf_max(ix.stats), avg_max) })
        .collect();
    let mut stats = LexStats {
        postings: qt.iter().map(|t| t.postings.len()).sum(),
        matched_terms: qt.len(),
        bound: qt.iter().map(|t| t.bound).sum(),
        ..LexStats::default()
    };
    if qt.is_empty() {
        stats.method = "no terms";
        return Ok((Vec::new(), stats));
    }
    // decreasing bounds; suffix[i] bounds what terms after i can still add
    qt.sort_by(|a, b| b.bound.total_cmp(&a.bound).then(a.pos.cmp(&b.pos)));
    let m = qt.len();
    let mut suffix = vec![0.0; m];
    for i in (0..m.saturating_sub(1)).rev() {
        suffix[i] = suffix[i + 1] + qt[i + 1].bound;
    }
    let mut scorer = Scorer::new(ix, terms);
    let slots = allowed.len();
    let cut = |theta: f64| theta * (1.0 - PRUNE_MARGIN);
    // this thread's last search left them as a search needs them (one that failed dropped them)
    let mut scratch = SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut()));
    if scratch.in_heap.len() < slots {
        scratch.in_heap.resize(slots, false);
    }

    if (n_allowed * m) as f64 <= FILTER_FIRST_SHARE * stats.postings as f64 {
        stats.method = "filter-first";
        let mut floor = Floor::new(k, std::mem::take(&mut scratch.in_heap));
        let mut found = Vec::new();
        for slot in allowed.ones() {
            let theta = fixed.unwrap_or_else(|| floor.value());
            if stats.bound < cut(theta) {
                break;
            }
            let mut partial = 0.0;
            let mut matched = false;
            let mut abandoned = false;
            for (i, t) in qt.iter().enumerate() {
                if let Some(p) = scorer.get(t.pos, slot)? {
                    partial += scorer.weight(t.pos, p);
                    matched = true;
                }
                if partial + suffix[i] < cut(theta) {
                    abandoned = true;
                    break;
                }
            }
            if !matched {
                continue;
            }
            stats.candidates += 1;
            if abandoned {
                continue;
            }
            let score = scorer.exact(slot)?.unwrap_or(0.0);
            stats.scored += 1;
            floor.update(slot, score);
            found.push((slot, score));
        }
        scratch.in_heap = floor.release();
        SCRATCH.with(|s| *s.borrow_mut() = scratch);
        return Ok((found, stats));
    }

    stats.method = "taat";
    let mut acc = std::mem::take(&mut scratch.acc);
    if acc.len() < slots {
        acc.resize(slots, 0.0);
    }
    let mut touched = std::mem::take(&mut scratch.touched);
    let mut floor = Floor::new(k, std::mem::take(&mut scratch.in_heap));
    let mut theta = fixed.unwrap_or(0.0);
    // per scope: idf × (k1 + 1) for the current term, and k1 × b / avg; the weight is then
    // c1 × tf / (tf + k1 (1 − b) + c3 × len), which differs from `weight` only by rounding
    let scopes = ix.stats.len();
    let c3: Vec<f64> = ix.stats.iter().map(|st| if st.avg_len() > 0.0 { K1 * B / st.avg_len() } else { 0.0 }).collect();
    let mut c1 = vec![f64::NAN; scopes];
    let mut i = 0;
    while i < m {
        if i > 0 && suffix[i - 1] < cut(theta) {
            break;
        }
        let t = &qt[i];
        c1.fill(f64::NAN);
        stats.walked += t.postings.entries();
        let pos = t.pos;
        t.postings.walk(ix.store, |p| {
            if !allowed.get(p.slot as usize) {
                return;
            }
            let sc = p.scope as usize;
            if c1[sc].is_nan() {
                c1[sc] = scorer.idf(pos, sc) * (K1 + 1.0);
            }
            let tf = p.tf as f64;
            let w = c1[sc] * tf / (tf + K1 * (1.0 - B) + c3[sc] * p.len as f64);
            let a = &mut acc[p.slot as usize];
            if *a == 0.0 {
                touched.push(p.slot);
            }
            *a += w;
            floor.update(p.slot, *a);
        })?;
        i += 1;
        if fixed.is_none() {
            floor.refresh(&acc);
            theta = theta.max(floor.value());
        }
    }
    stats.candidates = touched.len();
    let remaining = if i == 0 { stats.bound } else { suffix[i - 1] };
    if fixed.is_none() && i < m && k != usize::MAX {
        // The k best chunks so far are k chunks: the lowest of their exact scores is a floor
        // under the final k-th score, and a much higher one than their partial sums, which
        // lack every term not walked yet. A few hundred lookups here spare most of the
        // survivors below.
        let mut best = floor.slots();
        if best.len() == k {
            best.sort_unstable();
            let mut lowest = f64::INFINITY;
            for s in best {
                lowest = lowest.min(scorer.exact(s)?.unwrap_or(0.0));
            }
            theta = theta.max(lowest);
        }
    }
    let mut survivors: Vec<u32> = touched.iter().copied().filter(|&s| acc[s as usize] + remaining >= cut(theta)).collect();
    // in slot order, so the lookups below read each block of a term once
    survivors.sort_unstable();
    stats.survivors = survivors.len();
    let mut mask: Option<Bitmap> = None;
    let build_mask = |survivors: &[u32]| {
        let mut b = Bitmap::new(slots);
        for &s in survivors {
            b.set(s as usize);
        }
        b
    };
    for j in i..m {
        let t = &qt[j];
        if survivors.len() * LOOKUP_COST < t.postings.len() {
            stats.lookups += survivors.len();
            for &s in &survivors {
                if let Some(p) = scorer.get(t.pos, s)? {
                    acc[s as usize] += scorer.weight(t.pos, p);
                }
            }
        } else {
            let mask = mask.get_or_insert_with(|| build_mask(&survivors));
            stats.walked += t.postings.entries();
            let pos = t.pos;
            t.postings.walk(ix.store, |p| {
                if mask.get(p.slot as usize) {
                    acc[p.slot as usize] += scorer.weight(pos, p);
                }
            })?;
        }
        if fixed.is_none() {
            for &s in &survivors {
                floor.update(s, acc[s as usize]);
            }
            floor.refresh(&acc);
            theta = theta.max(floor.value());
        }
        let before = survivors.len();
        survivors.retain(|&s| acc[s as usize] + suffix[j] >= cut(theta));
        if survivors.len() != before {
            if let Some(mask) = mask.as_mut() {
                *mask = build_mask(&survivors);
            }
        }
    }
    let mut found: Vec<(u32, f64)> = Vec::new();
    for &s in survivors.iter().filter(|&&s| acc[s as usize] >= cut(theta)) {
        if let Some(score) = scorer.exact(s)? {
            found.push((s, score));
        }
    }
    stats.scored = found.len();
    // as they were, for the thread's next search
    if acc.len() * 8 <= ACC_KEEP {
        for &s in &touched {
            acc[s as usize] = 0.0;
        }
        touched.clear();
        SCRATCH.with(|s| *s.borrow_mut() = Scratch { acc, touched, in_heap: floor.release() });
    }
    Ok((found, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;
    use std::sync::Arc;

    fn store() -> Arc<Store> {
        Arc::new(Store::create(Arc::new(SimIo::new()), 64).unwrap())
    }

    fn lens(n: usize) -> Vec<u32> {
        (0..n).map(|i| 10 + (i % 7) as u32).collect()
    }

    fn posting(slot: u32, tf: u32, len: u32, scope: u32) -> Posting {
        Posting { slot, tf: tf as u16, len: len as u16, scope }
    }

    #[test]
    fn postings_survive_inserts_deletes_reuse_merges_and_rows() {
        for keep in [true, false] {
            let st = store();
            let lens = lens(5000);
            let _ = keep;
            let mut p = Postings::default();
            let mut model: std::collections::BTreeMap<u32, u32> = Default::default();
            let mut x = 7u64;
            let mut rand = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            for step in 0..20000 {
                let slot = (rand() % 5000) as u32;
                if model.contains_key(&slot) {
                    model.remove(&slot);
                    p.remove(&st, slot, slot % 3).unwrap();
                } else if step % 3 == 2 {
                    continue;
                } else {
                    let tf = 1 + (rand() % 9) as u32;
                    model.insert(slot, tf);
                    p.insert(&st, posting(slot, tf, lens[slot as usize], slot % 3)).unwrap();
                }
                if step % 997 == 0 {
                    let got: Vec<(u32, u32)> = p.iter(&st).iter().map(|q| (q.slot, q.tf as u32)).collect();
                    let want: Vec<(u32, u32)> = model.iter().map(|(&s, &t)| (s, t)).collect();
                    assert_eq!(got, want);
                    assert_eq!(p.len(), model.len());
                    for (&s, &t) in &model {
                        assert!(p.frontier[(t as usize).min(FRONT - 1)] <= lens[s as usize], "frontier is not a lower bound");
                        assert!(p.max_tf >= t);
                    }
                    for scope in 0..3 {
                        assert_eq!(p.df(scope), model.keys().filter(|&&s| s % 3 == scope).count() as u32, "df of scope {scope}");
                    }
                }
                if step % 2500 == 1 {
                    let mut cp = st.checkpoint();
                    p.flush(&st, &mut cp).unwrap();
                    let rel = cp.finish(b"s", step as u64).unwrap();
                    st.release(rel);
                    assert!(!p.is_dirty());
                    let mut row = [0u32; META_ROW];
                    p.to_row(&mut row);
                    // a query straight from the row sees the same postings
                    let l = Postings::load_row(&st, &row, step % 5000 < 2500).unwrap();
                    assert_eq!(l.len(), model.len());
                    for scope in 0..3 {
                        assert_eq!(l.df(scope), p.df(scope));
                    }
                    for (&s, &t) in &model {
                        assert_eq!(l.get(&st, s).unwrap().map(|q| q.tf as u32), Some(t));
                    }
                    p = Postings::from_row(&st, &row).unwrap();
                    assert_eq!(p.len(), model.len());
                    if model.len() > INLINE {
                        assert_eq!(p.resident_bytes(), p.df.capacity() * 8 + 96, "a term read from its row holds no run");
                    }
                }
            }
            for (&s, &t) in &model {
                assert_eq!(p.tf(&st, s), Some(t));
            }
        }
    }

    #[test]
    fn packed_runs_round_trip_and_refuse_damage() {
        let mut x = 3u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for scopes in [1u64, 5] {
            for n in [0usize, 1, 2, 9, 300, 5000] {
                let mut slot = 0u32;
                let v: Vec<Posting> = (0..n)
                    .map(|i| {
                        slot += if i == 0 { (rand() % 100_000) as u32 } else { 1 + (rand() % if i % 7 == 0 { 3_000_000 } else { 40 }) as u32 };
                        Posting { slot, tf: match i % 50 { 0 => 1 + (rand() % 65_535) as u16, 1 => 254 + (rand() % 3) as u16, _ => 1 + (rand() % 6) as u16 }, len: (rand() % 65_536) as u16, scope: (rand() % scopes) as u32 * 1000 }
                    })
                    .collect();
                let bytes = pack(&v);
                assert_eq!(unpack(&bytes, n).as_deref(), Some(&v[..]), "{n} postings, {scopes} scopes");
                if n > 2 {
                    assert!(bytes.len() < n * POSTING_BYTES * 3 / 4, "{} bytes for {n} postings", bytes.len());
                    assert_eq!(unpack(&bytes[..bytes.len() - 1], n), None, "a cut run");
                    assert_eq!(unpack(&bytes, n - 1), None, "bytes left over");
                }
            }
        }
    }

    /// A long run is written in blocks and read by block: single slots through a reader in
    /// any order, everything by a walk, with a delta of new postings and tombstones on top.
    #[test]
    fn a_run_in_blocks_answers_like_the_whole_run() {
        let st = store();
        let mut x = 23u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for (n, scopes) in [(BLOCKED_MIN + 1, 1u64), (BLOCK * 40, 3), (BLOCK * 40 + 57, 1), (50_000, 2)] {
            let mut slot = 0u32;
            let v: Vec<Posting> = (0..n)
                .map(|_| {
                    slot += 1 + (rand() % 9) as u32;
                    Posting { slot, tf: 1 + (rand() % 300) as u16, len: 1 + (rand() % 900) as u16, scope: (rand() % scopes) as u32 }
                })
                .collect();
            assert_eq!(unpack_blocks(&pack_blocks(&v), n).as_deref(), Some(&v[..]));
            let mut p = Postings::default();
            p.apply(&st, &v).unwrap();
            let mut cp = st.checkpoint();
            p.flush(&st, &mut cp).unwrap();
            let mut row = [0u32; META_ROW];
            p.to_row(&mut row);
            let rel = cp.finish(b"s", n as u64).unwrap();
            st.release(rel);
            assert_eq!(p.base.kind, BLOCKED);
            // on top: deletes of base postings, a new posting between two old ones, one above all
            let mut model: std::collections::BTreeMap<u32, Posting> = v.iter().map(|q| (q.slot, *q)).collect();
            let mut p = Postings::from_row(&st, &row).unwrap();
            let mut changes: Vec<Posting> = v.iter().step_by(97).map(|q| Posting { slot: q.slot, tf: 0, len: 0, scope: q.scope }).collect();
            changes.push(Posting { slot: slot + 5, tf: 7, len: 70, scope: 0 });
            if let Some(gap) = v.windows(2).find(|w| w[1].slot > w[0].slot + 1) {
                changes.push(Posting { slot: gap[0].slot + 1, tf: 3, len: 33, scope: 0 });
            }
            for c in &changes {
                if c.tf == 0 {
                    model.remove(&c.slot);
                } else {
                    model.insert(c.slot, *c);
                }
            }
            p.apply(&st, &changes).unwrap();
            assert!(p.base.held().is_none(), "the changes are in the delta");
            for l in [p.load(&st, true, false).unwrap(), p.load(&st, false, false).unwrap(), p.load(&st, true, true).unwrap()] {
                assert_eq!(l.len(), model.len());
                let mut walked = Vec::new();
                l.walk(&st, |q| walked.push(q)).unwrap();
                walked.sort_by_key(|q| q.slot);
                assert_eq!(walked, model.values().copied().collect::<Vec<_>>(), "{n} postings");
                // lookups in slot order, backwards and at random, of slots present and absent
                let mut r = l.reader();
                for s in (0..slot + 8).step_by(3).chain((0..slot + 8).rev().step_by(501)) {
                    assert_eq!(r.get(&st, s).unwrap(), model.get(&s).copied(), "slot {s} of {n}");
                }
                for _ in 0..2000 {
                    let s = (rand() % (slot as u64 + 8)) as u32;
                    assert_eq!(r.get(&st, s).unwrap(), model.get(&s).copied());
                }
            }
            assert!(matches!(p.load(&st, true, false).unwrap().base, Base::Blocks(_)) && matches!(p.load(&st, false, false).unwrap().base, Base::Whole(_)));
        }
    }

    /// A term changed in its row holds what the same changes give a term kept open, until
    /// it outgrows the row and goes on as one.
    #[test]
    fn a_term_in_its_row_changes_like_any_other() {
        let st = store();
        let mut x = 17u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..300 {
            let mut row = EMPTY_ROW;
            let mut general = Postings::default();
            let mut model: std::collections::BTreeMap<u32, Posting> = Default::default();
            let mut scratch = Vec::new();
            let mut grown: Option<Postings> = None;
            for _ in 0..12 {
                // a commit: a few inserts into new or reused slots and deletes of live ones
                let mut changes = Vec::new();
                for _ in 0..rand() % 4 {
                    let live: Vec<u32> = model.keys().copied().collect();
                    if !live.is_empty() && rand() % 3 == 0 {
                        let s = live[(rand() % live.len() as u64) as usize];
                        model.remove(&s);
                        changes.push(Posting { slot: s, tf: 0, len: 0, scope: s % 2 });
                    } else {
                        let s = (rand() % 40) as u32;
                        if model.contains_key(&s) {
                            continue;
                        }
                        let p = posting(s, 1 + (rand() % 9) as u32, 5 + (rand() % 50) as u32, s % 2);
                        model.insert(s, p);
                        changes.push(p);
                    }
                }
                general.apply(&st, &changes).unwrap();
                match &mut grown {
                    Some(g) => g.apply(&st, &changes).unwrap(),
                    None => grown = apply_inline(&mut row, &changes, &mut scratch),
                }
                let want: Vec<Posting> = model.values().copied().collect();
                assert_eq!(general.iter(&st), want, "round {round}");
                let got = match &grown {
                    Some(g) => {
                        assert!(g.len() > INLINE || model.len() <= INLINE);
                        (g.iter(&st), g.len(), (0..2).map(|sc| g.df(sc)).collect::<Vec<_>>())
                    }
                    None => {
                        assert!(row_is_inline(&row) && model.len() <= INLINE);
                        assert_eq!(Postings::row_summary(&row), (model.len() as u32, 0));
                        let p = Postings::from_row(&st, &row).unwrap();
                        let l = Postings::load_row(&st, &row, true).unwrap();
                        assert_eq!((l.len(), l.df(0), l.df(1)), (p.len(), p.df(0), p.df(1)));
                        (p.iter(&st), p.len(), (0..2).map(|sc| p.df(sc)).collect::<Vec<_>>())
                    }
                };
                assert_eq!(got, (want, model.len(), (0..2).map(|sc| model.keys().filter(|s| *s % 2 == sc).count() as u32).collect::<Vec<_>>()), "round {round}");
            }
        }
    }

    /// A slot whose chunk is deleted keeps its posting in the base, hidden by a tombstone in
    /// the delta; the slot's next chunk takes the tombstone's place or leaves it there.
    #[test]
    fn a_reused_slot_never_shows_the_posting_of_the_chunk_before() {
        let st = store();
        let mut p = Postings::default();
        for s in 0..1000u32 {
            p.insert(&st, posting(s, 2, 30, 0)).unwrap();
        }
        // through a checkpoint: the base is a packed run in the file
        let mut cp = st.checkpoint();
        p.flush(&st, &mut cp).unwrap();
        let mut row = [0u32; META_ROW];
        p.to_row(&mut row);
        let rel = cp.finish(b"s", 1).unwrap();
        st.release(rel);
        let mut p = Postings::from_row(&st, &row).unwrap();
        p.apply(&st, &[posting(1000, 1, 10, 0), Posting { slot: 5, tf: 0, len: 0, scope: 0 }, Posting { slot: 7, tf: 0, len: 0, scope: 0 }, Posting { slot: 1000, tf: 0, len: 0, scope: 0 }]).unwrap();
        assert!(p.base.held().is_none() && p.base.len() > 700, "deletes do not load the base");
        assert_eq!((p.len(), p.df(0)), (998, 998));
        // slot 5 gets a chunk with the term again, slot 7 one without it
        p.insert(&st, posting(5, 9, 44, 0)).unwrap();
        for through_row in [false, true] {
            let l = if through_row {
                let mut cp = st.checkpoint();
                p.flush(&st, &mut cp).unwrap();
                p.to_row(&mut row);
                let rel = cp.finish(b"s", 2).unwrap();
                st.release(rel);
                Postings::load_row(&st, &row, false).unwrap()
            } else {
                p.load(&st, false, false).unwrap()
            };
            assert_eq!(l.len(), 999);
            assert_eq!(l.get(&st, 5).unwrap(), Some(posting(5, 9, 44, 0)));
            assert_eq!(l.get(&st, 7).unwrap(), None);
            assert_eq!(l.get(&st, 1000).unwrap(), None);
            assert_eq!(l.get(&st, 8).unwrap(), Some(posting(8, 2, 30, 0)));
            let mut seen = Vec::new();
            l.walk(&st, |q| seen.push((q.slot, q.tf))).unwrap();
            assert_eq!(seen.len(), 999, "each live posting is walked once");
            seen.sort_unstable();
            assert!(seen.contains(&(5, 9)) && !seen.iter().any(|&(s, _)| s == 7 || s == 1000));
            assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
        }
    }

    /// A synthetic index of 30 terms with very different document frequencies (single
    /// characters in most chunks, bigrams in few), two statistics scopes, deletes and reused
    /// slots; the answer must equal brute force at every k, with and without a filter.
    #[test]
    fn early_termination_matches_brute_force() {
        let st = store();
        let n = 20000usize;
        let mut x = 99u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let slot_len: Vec<u32> = (0..n).map(|_| 20 + (rand() % 400) as u32).collect();
        let slot_scope: Vec<u32> = (0..n).map(|i| (i % 3 == 0) as u32).collect();
        let id = |s: u32| format!("c{s:06}");
        let mut stats = vec![ScopeStats::default(), ScopeStats::default()];
        for i in 0..n {
            let sc = &mut stats[slot_scope[i] as usize];
            sc.n += 1;
            sc.total_len += slot_len[i] as u64;
        }
        let mut postings: Vec<Postings> = (0..30).map(|_| Postings::default()).collect();
        let mut holds: Vec<std::collections::HashSet<u32>> = vec![Default::default(); 30];
        // term t appears in a share of chunks that falls steeply with t
        for t in 0..30u32 {
            let share = if t < 12 { 0.6 - 0.04 * t as f64 } else { 0.02 / (t as f64 - 10.0) };
            for s in 0..n as u32 {
                if (rand() % 10000) as f64 / 10000.0 < share {
                    let tf = 1 + (rand() % 12) as u32;
                    postings[t as usize].insert(&st, posting(s, tf, slot_len[s as usize], slot_scope[s as usize])).unwrap();
                    holds[t as usize].insert(s);
                }
            }
        }
        // deletes (statistics kept simple: they only loosen the bounds)
        for s in (0..n as u32).step_by(13) {
            for (t, p) in postings.iter_mut().enumerate() {
                if holds[t].contains(&s) {
                    p.remove(&st, s, slot_scope[s as usize]).unwrap();
                }
            }
        }
        // half the terms go through a checkpoint and are read back from their rows
        let mut cp = st.checkpoint();
        let mut rows = vec![[0u32; META_ROW]; 30];
        for (t, p) in postings.iter_mut().enumerate().step_by(2) {
            p.flush(&st, &mut cp).unwrap();
            p.to_row(&mut rows[t]);
        }
        let rel = cp.finish(b"s", 1).unwrap();
        st.release(rel);
        let ix = Index { store: &st, stats: &stats, id: &id };
        let all = Bitmap::from_fn(n, |i| i % 13 != 0);
        let some = Bitmap::from_fn(n, |i| i % 13 != 0 && i % 4 == 1);
        let few = Bitmap::from_fn(n, |i| i % 13 != 0 && i % 97 == 1);
        let queries: Vec<Vec<u32>> = vec![(0..30).collect(), (0..12).collect(), (12..30).collect(), vec![0, 1, 2, 25, 28], vec![29]];
        for terms in &queries {
            let qt: Vec<(u32, Arc<Loaded>)> = terms
                .iter()
                .map(|&t| (t, Arc::new(if t % 2 == 0 { Postings::load_row(&st, &rows[t as usize], t % 4 == 0).unwrap() } else { postings[t as usize].load(&st, false, true).unwrap() })))
                .collect();
            for allowed in [&all, &some, &few] {
                let n_allowed = allowed.count();
                // brute force in query order
                let mut sc = Scorer::new(&ix, &qt);
                let mut expected: Vec<(u32, f64)> = allowed.ones().filter_map(|s| sc.exact(s).unwrap().map(|v| (s, v))).collect();
                expected.sort_by(|a, b| by_score_then_id(&id, *a, *b));
                for k in [1usize, 10, 100, 3000, expected.len() + 1] {
                    let (got, st) = topk(&ix, &qt, allowed, n_allowed, k).unwrap();
                    assert_eq!(got, expected[..k.min(expected.len())], "terms {terms:?} k {k} ({st:?})");
                    if k <= 10 && terms.len() == 30 && allowed.count() > 10000 {
                        assert!(st.walked < st.postings, "every posting walked at k={k}: {st:?}");
                    }
                }
                for (rank, &(slot, score)) in expected.iter().enumerate().step_by(997) {
                    assert_eq!(rank_of(&ix, &qt, allowed, n_allowed, slot).unwrap(), Some((rank + 1, score)), "terms {terms:?} rank of {slot}");
                }
            }
        }
    }

    /// E12: a changed term shares its runs with the queries instead of decoding and copying
    /// them for each one; what a query decoded of a term at rest goes with the term when a
    /// commit opens it, and comes back to the queries at the checkpoint. Through all of it a
    /// query sees what a plain map of the postings says.
    #[test]
    fn a_changed_term_shares_its_runs_with_queries() {
        use std::collections::BTreeMap;
        let mut x = 71u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for (n, lazy) in [(600usize, false), (600, true), (9000, false), (9000, true)] {
            let st = store();
            let keep = !lazy;
            let mut slot = 0u32;
            let v: Vec<Posting> = (0..n)
                .map(|_| {
                    slot += 1 + (rand() % 5) as u32;
                    Posting { slot, tf: 1 + (rand() % 9) as u16, len: 20 + (rand() % 500) as u16, scope: (rand() % 2) as u32 }
                })
                .collect();
            let mut model: BTreeMap<u32, Posting> = v.iter().map(|q| (q.slot, *q)).collect();
            let mut csn = 0u64;
            let mut rest = |p: &mut Postings, row: &mut [u32; META_ROW]| {
                csn += 1;
                let mut cp = st.checkpoint();
                p.flush(&st, &mut cp).unwrap();
                p.to_row(row);
                let rel = cp.finish(b"s", csn).unwrap();
                st.release(rel);
            };
            let same = |l: &Loaded, model: &BTreeMap<u32, Posting>, top: u32, what: &str| {
                assert_eq!(l.len(), model.len(), "{what}");
                let mut walked = Vec::new();
                l.walk(&st, |q| walked.push(q)).unwrap();
                walked.sort_by_key(|q| q.slot);
                assert_eq!(walked, model.values().copied().collect::<Vec<_>>(), "{what}");
                let mut r = l.reader();
                for s in (0..top + 40).step_by(7).chain((0..top + 40).rev().step_by(113)) {
                    assert_eq!(r.get(&st, s).unwrap(), model.get(&s).copied(), "{what}: slot {s}");
                }
            };
            let mut row = [0u32; META_ROW];
            let mut p = Postings::default();
            p.apply(&st, &v).unwrap();
            rest(&mut p, &mut row);
            assert!(p.at_rest(lazy).is_none(), "no query asked for the term");
            for round in 0..6 {
                // a query reads the term at rest; then a commit opens the term and takes over
                // what the query decoded
                let warm = Postings::load_row(&st, &row, lazy).unwrap();
                same(&warm, &model, slot, "at rest");
                let mut p = Postings::from_row(&st, &row).unwrap();
                p.adopt(&warm, keep);
                if let (true, Base::Whole(a)) = (keep, &warm.base) {
                    assert!(matches!(&p.base.mem, Mem::Shared(b) if Arc::ptr_eq(a, b)), "the base a query decoded goes with the term");
                }
                drop(warm);
                for commit in 0..8 {
                    // postings the term holds are deleted, some of them replaced; new ones
                    // come above everything
                    let mut changes = Vec::new();
                    let held: Vec<u32> = model.keys().copied().collect();
                    for _ in 0..(2 + round * 20) {
                        let s = held[(rand() % held.len() as u64) as usize];
                        if let Some(old) = model.remove(&s) {
                            changes.push(Posting { slot: s, tf: 0, len: 0, scope: old.scope });
                            if rand() % 3 == 0 {
                                let new = Posting { slot: s, tf: 1 + (rand() % 9) as u16, len: 20 + (rand() % 500) as u16, scope: (rand() % 2) as u32 };
                                changes.push(new);
                                model.insert(s, new);
                            }
                        }
                    }
                    for _ in 0..(1 + commit * 30) {
                        slot += 1 + (rand() % 5) as u32;
                        let new = Posting { slot, tf: 1 + (rand() % 9) as u16, len: 20 + (rand() % 500) as u16, scope: (rand() % 2) as u32 };
                        changes.push(new);
                        model.insert(slot, new);
                    }
                    p.apply(&st, &changes).unwrap();
                    let (a, b) = (p.load(&st, lazy, true).unwrap(), p.load(&st, lazy, true).unwrap());
                    same(&a, &model, slot, &format!("{n} postings, lazy {lazy}, round {round}, commit {commit}"));
                    assert!(Arc::ptr_eq(&a.delta, &b.delta), "two queries share the delta");
                    match (&a.base, &b.base) {
                        // under a budget a short base that no change brought into memory is decoded by each query
                        (Base::Whole(x), Base::Whole(y)) => assert!(Arc::ptr_eq(x, y) || (lazy && x.len() <= BLOCKED_MIN), "two queries share the base"),
                        (Base::Blocks(x), Base::Blocks(y)) => assert!(Arc::ptr_eq(x, y), "two queries share the directory"),
                        _ => panic!("two queries of one state read the term differently"),
                    }
                    // a check of the index reads the same and keeps nothing
                    same(&p.load(&st, lazy, false).unwrap(), &model, slot, "as a check reads it");
                }
                // the checkpoint: what the queries after it are handed is what the row says
                rest(&mut p, &mut row);
                let from_row = Postings::load_row(&st, &row, lazy).unwrap();
                same(&from_row, &model, slot, "from the row");
                match p.at_rest(lazy) {
                    Some(l) => {
                        same(&l, &model, slot, "handed on at the checkpoint");
                        assert_eq!((l.len(), l.frontier, l.max_tf, &l.df, l.overlap, l.entries()), (from_row.len(), from_row.frontier, from_row.max_tf, &from_row.df, from_row.overlap, from_row.entries()));
                        assert_eq!(matches!(l.base, Base::Blocks(_)), matches!(from_row.base, Base::Blocks(_)));
                    }
                    // only a short base under a budget, which no change brought into memory
                    None => assert!(lazy && !matches!(from_row.base, Base::Blocks(_)), "a term queries asked for is handed on ({n} postings, round {round})"),
                }
            }
        }
    }
}

//! Relational tables (E7): ordinary SQL tables in the same file, the same log and the same
//! transactions as the documents.
//!
//! A table is an ordered map from its encoded primary key to its encoded row (`DiskMap`), and
//! every secondary index is another ordered map whose keys are the indexed values followed by
//! the primary key. A `DiskMap` keeps its entries in sorted leaf pages of the store; only the
//! leaves' first keys are resident, plus the entries changed since the last checkpoint (the
//! delta). A checkpoint rewrites the leaves the delta touches, splitting a leaf that outgrows
//! its page and merging one that shrinks. A row longer than `INLINE_MAX` bytes keeps its head
//! in the leaf and the rest in a blob, so a scan that needs only the leading columns never
//! reads the long tail. (Before E14 the blob held the whole row, the head a second time:
//! such entries are read as they are until their row is written again, or a `VACUUM` writes
//! all of them the new way: `DiskMap::rest_only`.) The vectors of the rows lie in arrays of
//! their own (see `vectors`).
//!
//! A write transaction never touches these maps: its changes live in an `Overlay` (row images
//! and index entries relative to the committed maps, plus a working copy of the catalog) that
//! only the transaction's own statements read through (`View`). Commit turns the overlay into
//! logged `TableOp`s and applies them; replay and replicas apply the same operations and
//! derive the same index entries.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering as Atomic};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::delta::Delta;
use crate::error::{Error, Result};
use crate::hash::FastMap;
use crate::paged::{PagedArray, PagedMeta};
use crate::sql::{Action, Compiled, KeptPlan, OnFail, Stmt};
use crate::store::{BlobRef, Checkpoint, Store, PAGE};
use crate::value::{self, decode_one, decode_row_into, decode_row_over, decode_row_with, encode_key_as, encode_keys, encode_row, key_int, key_room, KeyAs, Type, Value};
use crate::vectors::{ArrayMeta, Arrays, Shared};

/// Bytes of rows that `DiskMap::set_vectors_apart` takes at a time.
const APART_AT_ONCE: usize = 4 << 20;

/// The longest encoded key (index columns plus primary key).
pub const MAX_KEY: usize = 2048;
/// A row up to this many bytes is stored whole in its leaf.
const INLINE_MAX: usize = 2000;
/// A longer row keeps this many leading bytes in the leaf; the rest is a blob.
const HEAD: usize = 1000;
/// An entry's flags: the row is all in the leaf, or continues in a blob that holds all of
/// it (as written before E14) or what comes after the head.
const IN_LEAF: u8 = 0;
const BLOB_WHOLE: u8 = 1;
const BLOB_REST: u8 = 2;
/// A leaf that has to be split is filled to this many bytes.
const FILL: usize = PAGE * 3 / 4;
/// A leaf smaller than this after a rewrite is merged into its right neighbour when both fit.
const MERGE_BELOW: usize = PAGE / 4;

// ---- the ordered map ----

/// A row as a scan sees it: whole, or the head of a long row with the address of the blob
/// that holds the rest of it (`rest`) or all of it.
#[derive(Clone, Copy)]
pub struct RowRef<'a> {
    head: &'a [u8],
    /// Where the rest lies: the blob, and whether it holds only what comes after the head.
    tail: Option<(BlobRef, bool, &'a Store)>,
    /// The vectors the row may refer to.
    vectors: Option<&'a Arrays>,
}

impl<'a> RowRef<'a> {
    /// A row that is all there.
    pub fn of(row: &'a [u8]) -> Self {
        RowRef { head: row, tail: None, vectors: None }
    }

    #[cfg(test)]
    fn head(&self) -> &'a [u8] {
        self.head
    }

    /// The whole row as it is stored: it may refer to vectors that lie apart.
    fn stored(&self) -> Result<Cow<'a, [u8]>> {
        match self.tail {
            None => Ok(Cow::Borrowed(self.head)),
            Some((blob, false, store)) => Ok(Cow::Owned(store.read_blob(blob)?)),
            Some((blob, true, store)) => {
                let mut row = Vec::with_capacity(self.head.len() + blob.len as usize);
                row.extend_from_slice(self.head);
                row.extend_from_slice(&store.read_blob(blob)?);
                Ok(Cow::Owned(row))
            }
        }
    }

    /// The whole row, with its vectors.
    pub fn full(&self) -> Result<Cow<'a, [u8]>> {
        let row = self.stored()?;
        match self.vectors {
            None => Ok(row),
            Some(v) => value::whole(&row, v).map(Cow::Owned).ok_or_else(|| self.undecodable("a row")),
        }
    }

    /// Why a row of `what` did not decode.
    fn undecodable(&self, what: &str) -> Error {
        self.vectors.and_then(Arrays::why).unwrap_or_else(|| Error::Corrupt(what.to_string(), "a row does not decode".into()))
    }

    /// The vectors of the row that lie apart: (column, length, number).
    fn apart(&self) -> Result<Vec<(usize, u32, u32)>> {
        if self.vectors.is_none() {
            return Ok(Vec::new());
        }
        if let Some(refs) = value::apart(self.head) {
            return Ok(refs);
        }
        value::apart(&self.stored()?).ok_or_else(|| self.undecodable("a row"))
    }
}

pub type Emit<'f> = dyn FnMut(&[u8], RowRef<'_>) -> Result<bool> + 'f;

/// What a checkpoint records: the pages, every leaf in key order (first key, page index,
/// entry count) and the page indexes free for reuse.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MapMeta {
    pages: PagedMeta,
    leaves: Vec<(Vec<u8>, u32, u32)>,
    free: Vec<u32>,
}

struct Leaf {
    first: Vec<u8>,
    page: u32,
    count: u32,
}

/// An entry as it is laid out in a leaf.
struct Stored {
    key: Vec<u8>,
    head: Vec<u8>,
    blob: Option<BlobRef>,
    /// The blob holds what comes after the head, not the whole row.
    rest: bool,
}

impl Stored {
    fn size(&self) -> usize {
        2 + 5 + self.key.len() + self.head.len() + if self.blob.is_some() { 16 } else { 0 }
    }
}

struct EntryRef<'a> {
    key: &'a [u8],
    head: &'a [u8],
    blob: Option<BlobRef>,
    rest: bool,
}

impl<'a> EntryRef<'a> {
    fn row(&self, store: &'a Store) -> RowRef<'a> {
        RowRef { head: self.head, tail: self.blob.map(|blob| (blob, self.rest, store)), vectors: None }
    }
}

fn count(page: &[u8]) -> usize {
    u16::from_le_bytes([page[0], page[1]]) as usize
}

/// Leaf layout: entry count (u16), one u16 offset per entry, then the entries in key order:
/// key length (u16), flags (u8: `IN_LEAF`, `BLOB_WHOLE` or `BLOB_REST`), inline length (u16),
/// the key, the inline bytes and, if the row continues in a blob, its address (16 bytes).
fn entry(page: &[u8], i: usize) -> EntryRef<'_> {
    let off = u16::from_le_bytes([page[2 + 2 * i], page[3 + 2 * i]]) as usize;
    let klen = u16::from_le_bytes([page[off], page[off + 1]]) as usize;
    let flags = page[off + 2];
    let split = flags == BLOB_WHOLE || flags == BLOB_REST;
    let ilen = u16::from_le_bytes([page[off + 3], page[off + 4]]) as usize;
    let key = &page[off + 5..off + 5 + klen];
    let head = &page[off + 5 + klen..off + 5 + klen + ilen];
    let blob = split.then(|| {
        let b = &page[off + 5 + klen + ilen..off + 5 + klen + ilen + 16];
        let w = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        BlobRef { page: w(0), off: w(1), len: w(2), crc: w(3) }
    });
    EntryRef { key, head, blob, rest: flags == BLOB_REST }
}

fn encode_leaf(entries: &[Stored]) -> Vec<u8> {
    let mut out = vec![0u8; PAGE];
    out[0..2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut pos = 2 + 2 * entries.len();
    for (i, e) in entries.iter().enumerate() {
        out[2 + 2 * i..4 + 2 * i].copy_from_slice(&(pos as u16).to_le_bytes());
        out[pos..pos + 2].copy_from_slice(&(e.key.len() as u16).to_le_bytes());
        out[pos + 2] = match (e.blob.is_some(), e.rest) {
            (false, _) => IN_LEAF,
            (true, false) => BLOB_WHOLE,
            (true, true) => BLOB_REST,
        };
        out[pos + 3..pos + 5].copy_from_slice(&(e.head.len() as u16).to_le_bytes());
        pos += 5;
        out[pos..pos + e.key.len()].copy_from_slice(&e.key);
        pos += e.key.len();
        out[pos..pos + e.head.len()].copy_from_slice(&e.head);
        pos += e.head.len();
        if let Some(b) = e.blob {
            for (j, w) in [b.page, b.off, b.len, b.crc].into_iter().enumerate() {
                out[pos + j * 4..pos + j * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            pos += 16;
        }
    }
    debug_assert!(pos <= PAGE);
    out
}

fn decode_leaf(page: &[u8]) -> Vec<Stored> {
    (0..count(page))
        .map(|i| {
            let e = entry(page, i);
            Stored { key: e.key.to_vec(), head: e.head.to_vec(), blob: e.blob, rest: e.rest }
        })
        .collect()
}

/// The first entry whose key is not below `key`.
fn lower_bound(page: &[u8], key: &[u8]) -> usize {
    let (mut lo, mut hi) = (0usize, count(page));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if entry(page, mid).key < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn range_ok(lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> bool {
    match (lo, hi) {
        (Bound::Included(a), Bound::Included(b)) => a <= b,
        (Bound::Included(a), Bound::Excluded(b)) | (Bound::Excluded(a), Bound::Included(b)) | (Bound::Excluded(a), Bound::Excluded(b)) => a < b,
        _ => true,
    }
}

fn below(lo: Bound<&[u8]>, key: &[u8]) -> bool {
    match lo {
        Bound::Included(a) => key < a,
        Bound::Excluded(a) => key <= a,
        Bound::Unbounded => false,
    }
}

fn beyond(hi: Bound<&[u8]>, key: &[u8]) -> bool {
    match hi {
        Bound::Included(b) => key > b,
        Bound::Excluded(b) => key >= b,
        Bound::Unbounded => false,
    }
}

/// Walk `base` in key order (from the last key down when `rev`: `base` and `over` then come
/// in that order) with the changes of `over` laid on top: an entry of `over` replaces the
/// base entry with the same key, a None hides it.
fn merge_scan<'o>(base: impl FnOnce(&mut Emit<'_>) -> Result<()>, over: impl Iterator<Item = (&'o Vec<u8>, &'o Option<Vec<u8>>)>, vectors: Option<&Arrays>, rev: bool, f: &mut Emit<'_>) -> Result<()> {
    // (the rows of `over` refer to `vectors`; those of `base` come as they are to be seen)
    let row = |v| RowRef { vectors, ..RowRef::of(v) };
    let mut over = over.peekable();
    if over.peek().is_none() {
        return base(f);
    }
    let mut stopped = false;
    base(&mut |k, r| {
        while let Some((ok, ov)) = over.peek() {
            // where the change lies from the base entry, in the direction walked
            let side = if rev { k.cmp(ok.as_slice()) } else { ok.as_slice().cmp(k) };
            match side {
                Ordering::Less => {
                    if let Some(v) = ov {
                        if !f(ok, row(v))? {
                            stopped = true;
                            return Ok(false);
                        }
                    }
                    over.next();
                }
                Ordering::Equal => {
                    let go = match ov {
                        Some(v) => f(ok, row(v))?,
                        None => true,
                    };
                    over.next();
                    stopped = !go;
                    return Ok(go);
                }
                Ordering::Greater => break,
            }
        }
        if !f(k, r)? {
            stopped = true;
            return Ok(false);
        }
        Ok(true)
    })?;
    if !stopped {
        for (ok, ov) in over {
            if let Some(v) = ov {
                if !f(ok, row(v))? {
                    break;
                }
            }
        }
    }
    Ok(())
}

pub struct DiskMap {
    store: Arc<Store>,
    pages: PagedArray<u8>,
    leaves: Vec<Leaf>,
    free: Vec<u32>,
    /// Entries put (Some) or deleted (None) since the last checkpoint.
    delta: Delta,
    delta_bytes: usize,
    /// Write long rows as before E14, the whole row in the blob: for the tests of reading
    /// such entries, which the files of earlier versions hold.
    whole: bool,
    /// The vectors of the rows, where they lie apart: in a map of rows with a VECTOR column
    /// (one of a file written before 0.14.0 gets them with a `VACUUM`).
    vectors: Option<Arrays>,
}

impl DiskMap {
    pub fn new(store: Arc<Store>, keep: bool) -> Self {
        DiskMap { pages: PagedArray::new(store.clone(), PAGE, keep), store, leaves: Vec::new(), free: Vec::new(), delta: Delta::new(), delta_bytes: 0, whole: false, vectors: None }
    }

    pub fn restore(store: Arc<Store>, meta: &MapMeta, keep: bool) -> Self {
        DiskMap {
            pages: PagedArray::restore(store.clone(), &meta.pages, keep),
            store,
            leaves: meta.leaves.iter().map(|(first, page, count)| Leaf { first: first.clone(), page: *page, count: *count }).collect(),
            free: meta.free.clone(),
            delta: Delta::new(),
            delta_bytes: 0,
            whole: false,
            vectors: None,
        }
    }

    /// Only after `flush`.
    pub fn meta(&self) -> MapMeta {
        debug_assert!(self.delta.is_empty(), "meta is taken after flush");
        MapMeta { pages: self.pages.meta(), leaves: self.leaves.iter().map(|l| (l.first.clone(), l.page, l.count)).collect(), free: self.free.clone() }
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.pages.set_keep(keep);
        if let Some(v) = &mut self.vectors {
            v.set_keep(keep);
        }
    }

    pub fn resident_bytes(&self) -> usize {
        self.pages.resident_bytes() + self.leaves.iter().map(|l| l.first.len() + 40).sum::<usize>() + self.delta_bytes + self.vectors.as_ref().map_or(0, Arrays::resident_bytes)
    }

    /// Bytes only a checkpoint can drop.
    pub fn delta_bytes(&self) -> usize {
        self.delta_bytes + self.vectors.as_ref().map_or(0, Arrays::dirty_bytes)
    }

    /// The entry as whoever reads the map sees it.
    fn seen<'a>(&'a self, row: RowRef<'a>) -> RowRef<'a> {
        RowRef { vectors: self.vectors.as_ref(), ..row }
    }

    fn leaf_of(&self, key: &[u8]) -> usize {
        self.leaves.partition_point(|l| l.first.as_slice() <= key).saturating_sub(1)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.with(key, |row| Ok(row.full()?.into_owned()))
    }

    /// Call `f` with the entry of `key`, if there is one, as a scan would give it: nothing
    /// is copied, and of a long row only the head is read until `f` asks for the rest.
    pub fn with<T>(&self, key: &[u8], f: impl FnOnce(RowRef<'_>) -> Result<T>) -> Result<Option<T>> {
        if let Some(v) = self.delta.get(key) {
            return v.as_ref().map(|v| f(self.seen(RowRef::of(v)))).transpose();
        }
        if self.leaves.is_empty() {
            return Ok(None);
        }
        let leaf = &self.leaves[self.leaf_of(key)];
        let page = self.pages.page(leaf.page as usize)?;
        let i = lower_bound(&page, key);
        if i < count(&page) {
            let e = entry(&page, i);
            if e.key == key {
                return f(self.seen(e.row(&self.store))).map(Some);
            }
        }
        Ok(None)
    }

    fn change(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        let size = |k: &[u8], v: &Option<Vec<u8>>| k.len() + v.as_ref().map_or(0, Vec::len) + 64;
        self.delta_bytes += size(&key, &value);
        let klen = key.len();
        if let Some(old) = self.delta.insert(key, value) {
            self.delta_bytes -= klen + old.as_ref().map_or(0, Vec::len) + 64;
        }
    }

    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.change(key, Some(value));
    }

    /// Many changes at once, as `put` and `delete` of each make them: the entries a
    /// transaction worked out for an index. One that takes away an entry that is not there
    /// is left out (the transaction put a row and took it away again). Where all of them
    /// put, and they are no small part of what the map holds since its checkpoint, the two
    /// are gone through together once.
    fn take(&mut self, changes: Delta) -> Result<()> {
        if changes.len() < self.delta.len() / 8 || changes.iter().any(|(_, v)| v.is_none()) {
            for (key, value) in changes {
                match value {
                    Some(value) => self.put(key, value),
                    None => {
                        if self.with(&key, |_| Ok(()))?.is_some() {
                            self.delete(key);
                        }
                    }
                }
            }
            return Ok(());
        }
        self.delta.absorb(changes);
        self.delta_bytes = self.delta.iter().map(|(k, v)| k.len() + v.as_ref().map_or(0, Vec::len) + 64).sum();
        Ok(())
    }

    pub fn delete(&mut self, key: Vec<u8>) {
        self.change(key, None);
    }

    /// The vectors the row of `key` keeps apart: (column, length, number).
    pub fn apart(&self, key: &[u8]) -> Result<Vec<(usize, u32, u32)>> {
        if self.vectors.is_none() {
            return Ok(Vec::new());
        }
        Ok(self.with(key, |r| r.apart())?.unwrap_or_default())
    }

    /// `put` of a whole row: where the map keeps vectors apart, they go there. One that the
    /// row had in the same column before keeps its number (see `vectors`).
    pub fn put_row(&mut self, key: Vec<u8>, row: &[u8]) -> Result<()> {
        let mut old = self.apart(&key)?;
        let Some(vectors) = &mut self.vectors else {
            self.put(key, row.to_vec());
            return Ok(());
        };
        let new = value::set_apart(row, &mut |c, v| {
            if !Arrays::takes(v.len()) {
                return Ok(None);
            }
            if let Some(i) = old.iter().position(|o| o.0 == c) {
                if vectors.is(old[i].1, old[i].2, v)? {
                    return Ok(Some(old.swap_remove(i).2));
                }
            }
            vectors.add(v).map(Some)
        });
        let new = new.unwrap_or_else(|| Err(corrupt("a row does not decode")))?;
        for (_, dim, number) in old {
            vectors.let_go(dim, number);
        }
        self.put(key, new);
        Ok(())
    }

    /// `delete` of a row, with its vectors.
    pub fn delete_row(&mut self, key: Vec<u8>) -> Result<()> {
        for (_, dim, number) in self.apart(&key)? {
            if let Some(v) = &mut self.vectors {
                v.let_go(dim, number);
            }
        }
        self.delete(key);
        Ok(())
    }

    /// Keep the vectors of the rows apart from here on, those there are as well: what an
    /// earlier version wrote. The rows are written again within this checkpoint, some
    /// megabytes of them at a time.
    pub fn set_vectors_apart(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        if self.vectors.is_some() {
            return Ok(());
        }
        self.vectors = Some(Arrays::new(self.store.clone(), self.pages.keeps()));
        self.whole = false;
        let mut after: Option<Vec<u8>> = None;
        loop {
            let (mut rows, mut bytes) = (Vec::new(), 0);
            let lo = after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            self.scan(lo, Bound::Unbounded, &mut |k, r| {
                let row = r.full()?.into_owned();
                bytes += row.len();
                rows.push((k.to_vec(), row));
                Ok(bytes < APART_AT_ONCE)
            })?;
            let Some((last, _)) = rows.last() else { return Ok(()) };
            after = Some(last.clone());
            for (key, row) in rows {
                self.put_row(key, &row)?;
            }
            self.flush(cp)?;
        }
    }

    /// `Arrays::pack`, and the rows that name a vector which moved.
    pub fn pack_vectors(&mut self) -> Result<HashMap<(u32, u32), u32>> {
        let Some(vectors) = &mut self.vectors else { return Ok(HashMap::new()) };
        let moved = vectors.pack()?;
        if moved.is_empty() {
            return Ok(moved);
        }
        let mut rows = Vec::new();
        self.scan(Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
            if r.apart()?.iter().any(|&(_, dim, n)| moved.contains_key(&(dim, n))) {
                let row = value::renumbered(&r.stored()?, &|dim, n| moved.get(&(dim, n)).copied()).ok_or_else(|| r.undecodable("a row"))?;
                rows.push((k.to_vec(), row));
            }
            Ok(true)
        })?;
        for (k, row) in rows {
            self.put(k, row);
        }
        Ok(moved)
    }

    fn scan_leaves(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>, f: &mut Emit<'_>) -> Result<()> {
        if self.leaves.is_empty() {
            return Ok(());
        }
        let start = match lo {
            Bound::Unbounded => 0,
            Bound::Included(k) | Bound::Excluded(k) => self.leaf_of(k),
        };
        for (li, leaf) in self.leaves.iter().enumerate().skip(start) {
            if li > start && beyond(hi, &leaf.first) {
                break;
            }
            let page = self.pages.page(leaf.page as usize)?;
            let n = count(&page);
            let mut i = match lo {
                Bound::Included(k) | Bound::Excluded(k) if li == start => lower_bound(&page, k),
                _ => 0,
            };
            while i < n {
                let e = entry(&page, i);
                i += 1;
                if below(lo, e.key) {
                    continue;
                }
                if beyond(hi, e.key) {
                    return Ok(());
                }
                if !f(e.key, self.seen(e.row(&self.store)))? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// The leaves from the last key of the range down.
    fn scan_leaves_rev(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>, f: &mut Emit<'_>) -> Result<()> {
        if self.leaves.is_empty() {
            return Ok(());
        }
        let start = match hi {
            Bound::Unbounded => self.leaves.len() - 1,
            Bound::Included(k) | Bound::Excluded(k) => self.leaf_of(k),
        };
        for li in (0..=start).rev() {
            let leaf = &self.leaves[li];
            let page = self.pages.page(leaf.page as usize)?;
            let n = count(&page);
            // in the leaf that holds the upper bound: from the first entry not below it down
            let mut i = match hi {
                Bound::Included(k) | Bound::Excluded(k) if li == start => (lower_bound(&page, k) + 1).min(n),
                _ => n,
            };
            while i > 0 {
                i -= 1;
                let e = entry(&page, i);
                if beyond(hi, e.key) {
                    continue;
                }
                if below(lo, e.key) {
                    return Ok(());
                }
                if !f(e.key, self.seen(e.row(&self.store)))? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Call `f` with every entry in the range, in key order, until it returns false.
    pub fn scan(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>, f: &mut Emit<'_>) -> Result<()> {
        self.scan_dir(lo, hi, false, f)
    }

    /// `scan`, from the last key of the range down when `rev`.
    pub fn scan_dir(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>, rev: bool, f: &mut Emit<'_>) -> Result<()> {
        if !range_ok(lo, hi) {
            return Ok(());
        }
        let over = self.delta.range((lo, hi));
        if rev {
            merge_scan(|g| self.scan_leaves_rev(lo, hi, g), over.rev(), self.vectors.as_ref(), true, f)
        } else {
            merge_scan(|g| self.scan_leaves(lo, hi, g), over, self.vectors.as_ref(), false, f)
        }
    }

    /// Long rows written before E14 lie whole in their blobs, their first `HEAD` bytes in the
    /// leaf a second time. Write the blobs of such rows again without those bytes, within
    /// this checkpoint (the old blobs go with it), and say so in the leaves, whose entries
    /// keep their size. Returns how many rows that were. Rows changed since the last
    /// checkpoint are left to `flush`, which is to follow in the same checkpoint.
    pub fn rest_only(&mut self, cp: &mut Checkpoint<'_>) -> Result<u64> {
        let mut changed = 0u64;
        let mut todo: Vec<(usize, usize, BlobRef)> = Vec::new();
        for l in 0..self.leaves.len() {
            let p = self.leaves[l].page as usize;
            {
                let page = self.pages.page(p)?;
                for i in 0..count(&page) {
                    let off = u16::from_le_bytes([page[2 + 2 * i], page[3 + 2 * i]]) as usize;
                    if page[off + 2] == BLOB_WHOLE {
                        let e = entry(&page, i);
                        // what was changed since the last checkpoint is written by `flush`
                        if !self.delta.contains_key(e.key) {
                            todo.push((off, e.head.len(), e.blob.expect("an entry with a blob")));
                        }
                    }
                }
            }
            if todo.is_empty() {
                continue;
            }
            for (off, head, blob) in todo.drain(..) {
                let row = self.store.read_blob(blob)?;
                let rest = row.get(head..).filter(|r| !r.is_empty()).ok_or_else(|| corrupt(format!("a long row of {} bytes with {head} of them in its leaf", row.len())))?;
                let new = cp.blob(rest)?;
                cp.release_blob(blob);
                let page = self.pages.row_mut(p)?;
                let klen = u16::from_le_bytes([page[off], page[off + 1]]) as usize;
                let at = off + 5 + klen + head;
                page[off + 2] = BLOB_REST;
                for (j, w) in [new.page, new.off, new.len, new.crc].into_iter().enumerate() {
                    page[at + j * 4..at + j * 4 + 4].copy_from_slice(&w.to_le_bytes());
                }
                changed += 1;
            }
            // not all of a large table in memory before the first page of it is written
            if l % 256 == 255 {
                self.pages.flush(cp)?;
            }
        }
        Ok(changed)
    }

    /// Write the delta into the leaves through the checkpoint.
    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        if !self.delta.is_empty() {
            let delta = std::mem::take(&mut self.delta);
            self.delta_bytes = 0;
            let whole = self.whole;
            let store_new = |cp: &mut Checkpoint<'_>, key: Vec<u8>, value: Vec<u8>| -> Result<Stored> {
                if value.len() > INLINE_MAX {
                    let blob = cp.blob(if whole { &value } else { &value[HEAD..] })?;
                    Ok(Stored { key, head: value[..HEAD].to_vec(), blob: Some(blob), rest: !whole })
                } else {
                    Ok(Stored { key, head: value, blob: None, rest: false })
                }
            };
            if self.leaves.is_empty() {
                let mut entries = Vec::new();
                for (k, v) in delta {
                    if let Some(v) = v {
                        entries.push(store_new(cp, k, v)?);
                    }
                }
                self.place(None, entries, false)?;
            } else {
                let mut groups: Vec<Vec<(Vec<u8>, Option<Vec<u8>>)>> = (0..self.leaves.len()).map(|_| Vec::new()).collect();
                for (k, v) in delta {
                    let i = self.leaf_of(&k);
                    groups[i].push((k, v));
                }
                // last leaf first, so leaves added or removed never shift an unprocessed one
                for i in (0..groups.len()).rev() {
                    let group = std::mem::take(&mut groups[i]);
                    if group.is_empty() {
                        continue;
                    }
                    let old = decode_leaf(&self.pages.page(self.leaves[i].page as usize)?);
                    // keys that all come after the last one (rows numbered in order): the
                    // leaves they leave behind will not be written to again and can be full
                    let appended = i + 1 == groups.len() && old.last().is_none_or(|last| group[0].0 > last.key);
                    let mut merged = Vec::with_capacity(old.len() + group.len());
                    let (mut a, mut b) = (old.into_iter().peekable(), group.into_iter().peekable());
                    loop {
                        let order = match (a.peek(), b.peek()) {
                            (Some(x), Some(y)) => x.key.cmp(&y.0),
                            (Some(_), None) => Ordering::Less,
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => break,
                        };
                        if order == Ordering::Less {
                            merged.push(a.next().unwrap());
                            continue;
                        }
                        if order == Ordering::Equal {
                            if let Some(blob) = a.next().unwrap().blob {
                                cp.release_blob(blob);
                            }
                        }
                        let (k, v) = b.next().unwrap();
                        if let Some(v) = v {
                            merged.push(store_new(cp, k, v)?);
                        }
                    }
                    self.place(Some(i), merged, appended)?;
                }
            }
        }
        if cp.compacting() {
            self.settle_blobs(cp)?;
            // a leaf that is gone keeps its page for the next split: not through a compaction
            for &page in &self.free {
                self.pages.drop_page(page as usize, cp);
            }
        }
        if let Some(v) = &mut self.vectors {
            v.flush(cp)?;
        }
        self.pages.flush(cp)
    }

    /// While compacting: the long rows kept at the end of the file are written lower down,
    /// and the leaves that name them with their new addresses.
    fn settle_blobs(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        let mut unwritten = 0;
        for li in 0..self.leaves.len() {
            let at = self.leaves[li].page as usize;
            let entries = {
                let page = self.pages.page(at)?;
                if !(0..count(&page)).any(|i| entry(&page, i).blob.is_some_and(|b| cp.unsettled(b))) {
                    continue;
                }
                decode_leaf(&page)
            };
            let mut entries = entries;
            let mut changed = false;
            for e in &mut entries {
                if let Some(old) = e.blob {
                    let new = cp.settle_blob(old)?;
                    changed |= new != old;
                    e.blob = Some(new);
                }
            }
            if changed {
                self.pages.set(at, &encode_leaf(&entries))?;
                unwritten += 1;
                if unwritten == crate::paged::SETTLE_FLUSH {
                    self.pages.flush(cp)?;
                    unwritten = 0;
                }
            }
        }
        Ok(())
    }

    fn page_for(&mut self, buf: &[u8]) -> Result<u32> {
        match self.free.pop() {
            Some(page) => {
                self.pages.set(page as usize, buf)?;
                Ok(page)
            }
            None => {
                let page = self.pages.rows() as u32;
                self.pages.push(buf)?;
                Ok(page)
            }
        }
    }

    /// Write `entries` (sorted) in place of leaf `at`, or as the first leaves when None: one
    /// leaf if they fit a page, several otherwise, none (the leaf is removed) if there are no
    /// entries. A small result absorbs the right neighbour when both fit.
    fn place(&mut self, at: Option<usize>, mut entries: Vec<Stored>, appended: bool) -> Result<()> {
        let Some(i) = at else {
            let mut leaves = Vec::new();
            // the first entries of a map come sorted and all at once (a table loaded in one go,
            // an index made over a table): their leaves are filled
            for piece in pieces(entries, PAGE - 64) {
                let page = self.page_for(&encode_leaf(&piece))?;
                leaves.push(Leaf { first: piece[0].key.clone(), page, count: piece.len() as u32 });
            }
            self.leaves = leaves;
            return Ok(());
        };
        let mut total = 2 + entries.iter().map(Stored::size).sum::<usize>();
        if !entries.is_empty() && total < MERGE_BELOW && i + 1 < self.leaves.len() {
            let right = decode_leaf(&self.pages.page(self.leaves[i + 1].page as usize)?);
            let right_size = right.iter().map(Stored::size).sum::<usize>();
            if total + right_size <= FILL {
                entries.extend(right);
                total += right_size;
                let gone = self.leaves.remove(i + 1);
                self.free.push(gone.page);
            }
        }
        if entries.is_empty() {
            let gone = self.leaves.remove(i);
            self.free.push(gone.page);
            return Ok(());
        }
        let parts = if total <= PAGE { vec![entries] } else { pieces(entries, if appended { PAGE - 64 } else { FILL }) };
        let mut leaves = Vec::with_capacity(parts.len());
        for (j, piece) in parts.iter().enumerate() {
            let buf = encode_leaf(piece);
            let page = if j == 0 {
                let page = self.leaves[i].page;
                self.pages.set(page as usize, &buf)?;
                page
            } else {
                self.page_for(&buf)?
            };
            leaves.push(Leaf { first: piece[0].key.clone(), page, count: piece.len() as u32 });
        }
        self.leaves.splice(i..i + 1, leaves);
        Ok(())
    }

    /// As of the last checkpoint: (leaf pages, entries, bytes of the rows kept in blobs).
    pub fn storage(&self) -> Result<(u64, u64, u64)> {
        let (mut entries, mut blobs) = (0u64, 0u64);
        for leaf in &self.leaves {
            let page = self.pages.page(leaf.page as usize)?;
            for i in 0..count(&page) {
                entries += 1;
                if let Some(blob) = entry(&page, i).blob {
                    blobs += blob.len as u64;
                }
            }
        }
        Ok((self.leaves.len() as u64, entries, blobs))
    }

    /// Give every page and blob back to the store: the map is being dropped.
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for leaf in &self.leaves {
            let page = self.pages.page(leaf.page as usize)?;
            for i in 0..count(&page) {
                if let Some(blob) = entry(&page, i).blob {
                    cp.release_blob(blob);
                }
            }
        }
        self.leaves.clear();
        self.free.clear();
        self.delta.clear();
        self.delta_bytes = 0;
        self.pages.release(cp);
        if let Some(v) = &mut self.vectors {
            v.release(cp);
        }
        Ok(())
    }

    #[cfg(test)]
    fn leaf_count(&self) -> usize {
        self.leaves.len()
    }
}

/// Split sorted entries into leaves filled to `fill` bytes.
fn pieces(entries: Vec<Stored>, fill: usize) -> Vec<Vec<Stored>> {
    let mut out = Vec::new();
    let mut piece = Vec::new();
    let mut size = 2;
    for e in entries {
        if size + e.size() > fill && !piece.is_empty() {
            out.push(std::mem::take(&mut piece));
            size = 2;
        }
        size += e.size();
        piece.push(e);
    }
    if !piece.is_empty() {
        out.push(piece);
    }
    out
}

// ---- the catalog ----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ty: Type,
    pub not_null: bool,
    /// The default as one encoded value.
    pub default: Option<Vec<u8>>,
    /// Kept apart on disk (`Declared`), so that files of earlier versions read as they are.
    #[serde(skip)]
    pub more: ColumnMore,
}

/// What a column declares beyond its type, NOT NULL and a constant default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColumnMore {
    /// `COLLATE NOCASE`: texts compare without regard to the case of A to Z.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nocase: bool,
    /// The type as it was written; None for a column without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared: Option<String>,
    /// The text of its DEFAULT. One that is no constant is computed for every new row
    /// (`ColumnDef::default` is None then).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// `GENERATED ALWAYS AS (expression)`, and whether it said STORED. Either way the value
    /// is computed when the row is written and lies in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<(String, bool)>,
    /// `NOT NULL ON CONFLICT ...`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub null_fails: Option<OnFail>,
    /// A dropped column of which rows may still hold values (see `ColumnDef::gone`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

impl ColumnDef {
    /// A dropped column: it has no name any more, and keeps its place so that the rows
    /// written before it was dropped read as they are.
    pub fn gone(&self) -> bool {
        self.name.is_empty()
    }

    pub fn default_value(&self) -> Value {
        self.default.as_deref().and_then(decode_one).unwrap_or(Value::Null)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexDef {
    pub id: u32,
    pub name: String,
    pub columns: Vec<u32>,
    pub unique: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableDef {
    pub id: u32,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    /// Primary key columns; empty for a table keyed by a hidden row number.
    pub pk: Vec<u32>,
    pub indexes: Vec<IndexDef>,
    #[serde(skip)]
    pub more: TableMore,
    /// The table's expressions, ready to be computed (`TableDef::compiled`).
    #[serde(skip)]
    pub ready: Ready,
}

/// Column numbers in `IndexDef::columns` from here on are not columns but the expressions of
/// `TableMore::parts`.
pub const EXPR: u32 = 1 << 24;

/// Tables and indexes with an id from here on are temporary: they are in memory only, never
/// in the log or in a checkpoint, and gone when the file is closed.
pub const TEMP: u32 = 1 << 31;

/// The expressions a table declares, bound once and shared by every copy of the definition
/// that declares the same.
#[derive(Default)]
pub struct Ready(OnceLock<std::result::Result<Arc<Compiled>, String>>);

impl Clone for Ready {
    fn clone(&self) -> Self {
        Ready::default()
    }
}

impl std::fmt::Debug for Ready {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("..")
    }
}

impl PartialEq for Ready {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// `[CONSTRAINT name] CHECK (text)`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub name: Option<String>,
    pub text: String,
}

/// `FOREIGN KEY (columns) REFERENCES table (parent)`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reference {
    pub name: Option<String>,
    pub columns: Vec<u32>,
    pub table: String,
    /// Empty: the primary key of that table.
    pub parent: Vec<String>,
    pub on_delete: Action,
    pub on_update: Action,
    pub deferred: bool,
}

/// What an index declares beyond its columns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexMore {
    /// Made by a UNIQUE of the table's declaration, not by CREATE INDEX.
    pub constraint: bool,
    /// The name that constraint was given.
    pub named: Option<String>,
    /// The CREATE INDEX as it was written, until the table is altered.
    pub sql: Option<String>,
    /// A partial index: the condition of the rows that are in it.
    pub filter: Option<String>,
    /// The columns said to be DESC (an index is read from either end, so it makes no
    /// difference to it).
    pub desc: Vec<bool>,
    pub fails: Option<OnFail>,
}

/// What a table declares beyond its columns, its primary key and its indexes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableMore {
    /// Every type is checked as STRICT says (they are anyway, but for a few conversions).
    pub strict: bool,
    pub without_rowid: bool,
    /// No number of a row that was there is ever given again.
    pub autoincrement: bool,
    /// The CREATE TABLE as it was written, until the table is altered.
    pub sql: Option<String>,
    /// How many of the UNIQUE constraints were declared before the PRIMARY KEY.
    pub pk_after: u32,
    /// The name the PRIMARY KEY was given.
    pub pk_named: Option<String>,
    pub pk_fails: Option<OnFail>,
    pub checks: Vec<Check>,
    pub references: Vec<Reference>,
    /// The expressions indexes are made of.
    pub parts: Vec<String>,
    /// By index id; an index without an entry declares nothing more.
    pub indexes: BTreeMap<u32, IndexMore>,
}

/// What a table declares, as it is written beside its definition.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Declared {
    pub name: String,
    pub columns: Vec<(String, ColumnMore)>,
    pub more: TableMore,
    /// The names of the indexes, by id: those of the table's constraints change with its own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<(u32, String)>,
}

impl Declared {
    fn of(def: &TableDef) -> Declared {
        let indexes = def.indexes.iter().map(|ix| (ix.id, ix.name.clone())).collect();
        Declared { name: def.name.clone(), columns: def.columns.iter().map(|c| (c.name.clone(), c.more.clone())).collect(), more: def.more.clone(), indexes }
    }

    /// Whether it says anything the definition does not.
    fn is_needed(def: &TableDef) -> bool {
        def.more != TableMore::default() || def.columns.iter().any(|c| c.more != ColumnMore::default() || c.gone())
    }

    fn text(&self) -> String {
        serde_json::to_string(self).expect("in-memory serialization cannot fail")
    }

    fn put_into(text: &str, def: &mut TableDef) -> Result<()> {
        let d: Declared = serde_json::from_str(text).map_err(|e| corrupt(format!("table {}: what it declares: {e}", def.name)))?;
        def.name = d.name;
        for (c, (name, more)) in def.columns.iter_mut().zip(d.columns) {
            c.name = name;
            c.more = more;
            if c.gone() {
                c.not_null = false;
                c.default = None;
            }
        }
        def.more = d.more;
        for (id, name) in d.indexes {
            if let Some(ix) = def.indexes.iter_mut().find(|ix| ix.id == id) {
                ix.name = name;
            }
        }
        def.ready = Ready::default();
        Ok(())
    }
}

impl TableDef {
    /// A table without columns.
    pub fn named(name: &str) -> TableDef {
        TableDef { id: 0, name: name.to_string(), columns: Vec::new(), pk: Vec::new(), indexes: Vec::new(), more: TableMore::default(), ready: Ready::default() }
    }

    pub fn is_temp(&self) -> bool {
        self.id >= TEMP
    }

    /// The column of this name, whatever the case it is written in.
    pub fn col(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.columns.iter().position(|c| c.name == name).or_else(|| self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)))
    }

    /// The columns there are, with their places: those dropped are passed over.
    pub fn live(&self) -> impl Iterator<Item = (usize, &ColumnDef)> {
        self.columns.iter().enumerate().filter(|(_, c)| !c.gone())
    }

    /// The expressions of the table, bound.
    pub fn compiled(&self) -> Result<&Arc<Compiled>> {
        self.ready.0.get_or_init(|| Compiled::of(self).map(Arc::new).map_err(|e| e.to_string())).as_ref().map_err(|e| corrupt(format!("table {}: {e}", self.name)))
    }

    /// Whether an index entry takes more than the row's values: an expression to compute.
    fn computes(&self) -> bool {
        !self.more.parts.is_empty() || self.more.indexes.values().any(|m| m.filter.is_some())
    }

    /// How the values of a column, or of an index's expression, are encoded in keys.
    pub fn key_as(&self, column: u32) -> KeyAs {
        if column >= EXPR {
            return KeyAs { fold: self.compiled().is_ok_and(|c| c.part_folds((column - EXPR) as usize)), mixed: true };
        }
        self.columns.get(column as usize).map_or(KeyAs::default(), |c| KeyAs { fold: c.more.nocase, mixed: c.ty.mixed() })
    }

    /// The type of the values of a key's column.
    pub fn key_type(&self, column: u32) -> Type {
        if column >= EXPR {
            return Type::Any;
        }
        self.columns.get(column as usize).map_or(Type::Int, |c| c.ty)
    }

    /// Whether new rows may take their key from the table's counter: a hidden row number, or
    /// a primary key that is one INTEGER column.
    pub fn int_key(&self) -> bool {
        self.pk.is_empty() || (self.pk.len() == 1 && self.columns[self.pk[0] as usize].ty == Type::Int && !self.more.without_rowid)
    }

    pub fn key_of(&self, row: &[Value]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.pk.iter().map(|&c| key_room(&row[c as usize])).sum());
        for &c in &self.pk {
            encode_key_as(&row[c as usize], self.key_as(c), &mut out)?;
        }
        check_key(&out, "primary key")?;
        Ok(out)
    }

    /// The values of a row that lead its entry in an index, encoded, and whether one of them
    /// is NULL. None for a row that is not in it (a partial index).
    pub fn index_prefix(&self, ix: &IndexDef, row: &[Value], room: usize) -> Result<Option<(Vec<u8>, bool)>> {
        let mut null = false;
        if !self.computes() {
            let mut out = Vec::with_capacity(ix.columns.iter().map(|&c| row.get(c as usize).map_or(1, key_room)).sum::<usize>() + room);
            for &c in &ix.columns {
                let v = row.get(c as usize).unwrap_or(&Value::Null);
                null |= v.is_null();
                encode_key_as(v, self.key_as(c), &mut out)?;
            }
            return Ok(Some((out, null)));
        }
        let compiled = self.compiled()?;
        if !compiled.in_index(ix.id, row)? {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(ix.columns.len() * 10 + room);
        for &c in &ix.columns {
            let computed;
            let v = if c >= EXPR {
                computed = compiled.part((c - EXPR) as usize, row)?;
                &computed
            } else {
                row.get(c as usize).unwrap_or(&Value::Null)
            };
            null |= v.is_null();
            encode_key_as(v, self.key_as(c), &mut out)?;
        }
        Ok(Some((out, null)))
    }

    /// The entry of a row in an index, if it has one there.
    pub fn index_key(&self, ix: &IndexDef, row: &[Value], pk: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some((mut out, _)) = self.index_prefix(ix, row, pk.len())? else { return Ok(None) };
        out.extend_from_slice(pk);
        check_key(&out, &ix.name)?;
        Ok(Some(out))
    }

    /// Columns the entries of these indexes are computed from: one past the highest indexed
    /// column, or all of them when there are expressions.
    pub fn index_width<'i>(&self, indexes: impl Iterator<Item = &'i IndexDef>) -> usize {
        let mut width = 0;
        for ix in indexes {
            if ix.columns.iter().any(|&c| c >= EXPR) || self.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some()) {
                return self.columns.len();
            }
            width = width.max(ix.columns.iter().map(|&c| c as usize + 1).max().unwrap_or(0));
        }
        width
    }

    /// The first `want` columns of a stored row; columns added after the row was written get
    /// their default.
    pub fn decode(&self, bytes: &[u8], want: usize) -> Result<Vec<Value>> {
        self.decode_ref(&RowRef::of(bytes), want)
    }

    /// The columns of a stored row marked in `used` (the others NULL), from the head of a long
    /// row when it holds them all.
    /// Into `out`, which a scan reuses from row to row.
    pub fn decode_used(&self, row: &RowRef<'_>, used: &[bool], out: &mut Vec<Value>) -> Result<()> {
        let used = &used[..used.len().min(self.columns.len())];
        let pad = |out: &mut Vec<Value>| {
            for c in out.len()..used.len() {
                out.push(if used[c] { self.columns[c].default_value() } else { Value::Null });
            }
        };
        if row.tail.is_some() && decode_row_into(row.head, used, out, row.vectors).is_some() {
            pad(out);
            return Ok(());
        }
        decode_row_into(&row.stored()?, used, out, row.vectors).ok_or_else(|| row.undecodable(&format!("table {}", self.name)))?;
        pad(out);
        Ok(())
    }

    /// The same into a row that is there already: the columns in `used` (whose last one is
    /// read) into their places, the others left as they are.
    pub fn decode_over(&self, row: &RowRef<'_>, used: &[bool], out: &mut [Value]) -> Result<()> {
        let from_head = if row.tail.is_some() { decode_row_over(row.head, used, out, row.vectors) } else { None };
        let n = match from_head {
            Some(n) => n,
            None => decode_row_over(&row.stored()?, used, out, row.vectors).ok_or_else(|| row.undecodable(&format!("table {}", self.name)))?,
        };
        for c in (n..used.len()).filter(|c| used[*c]) {
            out[c] = self.columns[c].default_value();
        }
        Ok(())
    }

    /// Where an index's entries hold the columns in `used`: for each value of an entry (its own
    /// columns, then the primary key) the place it has in a row, up to the last one needed.
    /// None when a column is not there as it was stored.
    pub fn covered(&self, ix: &IndexDef, used: &[bool]) -> Option<Vec<Option<usize>>> {
        let n = self.columns.len();
        let rowid = [n as u32];
        let pk: &[u32] = if self.pk.is_empty() { &rowid } else { &self.pk };
        let mut places: Vec<Option<usize>> = vec![None; ix.columns.len() + pk.len()];
        // (the number of a row without a key is always given)
        for c in (0..used.len()).filter(|c| used[*c]).chain(if self.pk.is_empty() { Some(n) } else { None }) {
            if c < n && (self.key_as(c as u32) != KeyAs::default() || matches!(self.columns[c].ty, Type::Vector(_) | Type::Json)) {
                return None;
            }
            let at = ix.columns.iter().chain(pk).position(|k| *k as usize == c)?;
            places[at] = Some(c);
        }
        places.truncate(places.iter().rposition(Option::is_some).map_or(0, |i| i + 1));
        Some(places)
    }

    /// The same from a scan's row: the head alone when it holds the wanted columns.
    pub fn decode_ref(&self, row: &RowRef<'_>, want: usize) -> Result<Vec<Value>> {
        let want = want.min(self.columns.len());
        let from_head = if row.tail.is_some() { decode_row_with(row.head, want, row.vectors) } else { None };
        let mut out = match from_head {
            Some(out) => out,
            None => decode_row_with(&row.stored()?, want, row.vectors).ok_or_else(|| row.undecodable(&format!("table {}", self.name)))?,
        };
        for c in out.len()..want {
            out.push(self.columns[c].default_value());
        }
        Ok(out)
    }

    /// Whether the table has a column of vectors.
    fn has_vectors(&self) -> bool {
        self.columns.iter().any(|c| matches!(c.ty, Type::Vector(_)))
    }
}

impl TableDef {
    /// Take an index out of the definition, with what it declares. (Its expressions keep
    /// their places among the others'.)
    fn forget_index(&mut self, id: u32) {
        self.indexes.retain(|ix| ix.id != id);
        self.more.indexes.remove(&id);
        let used = self.indexes.iter().flat_map(|ix| &ix.columns).filter(|c| **c >= EXPR).map(|c| (c - EXPR) as usize + 1).max().unwrap_or(0);
        self.more.parts.truncate(used);
    }
}

pub fn check_key(key: &[u8], what: &str) -> Result<()> {
    if key.len() > MAX_KEY {
        return Err(Error::Invalid(format!("{what}: a key of {} bytes; the limit is {MAX_KEY}", key.len())));
    }
    Ok(())
}

/// The key of a hidden row number.
pub fn rowid_key(id: i64) -> Vec<u8> {
    encode_keys(&[Value::Int(id)]).expect("an integer encodes")
}

/// How a retrieval index cuts a row's text into chunks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Chunking {
    /// The whole text is one chunk.
    Whole,
    /// Pieces of at most `size` characters, each starting with the last `overlap` characters
    /// of the one before, cut at paragraph, line or sentence ends where there is one.
    Chars { size: u32, overlap: u32 },
}

/// Where a retrieval index's vectors come from.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum VectorSource {
    /// Nowhere: the index is lexical only.
    None,
    /// A VECTOR column of the row (one chunk per row); NULL means not embedded yet.
    Column(u32),
    /// The embedding model registered under the index's model name. `asynchronous` commits
    /// a row before its vectors exist; otherwise the commit computes them.
    Model { asynchronous: bool },
}

/// A retrieval index over a table: each row is a document whose chunks, postings and vectors
/// the engine derives in the transaction that writes the row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetrievalDef {
    /// Also the id of the space that holds the index.
    pub id: u32,
    pub name: String,
    pub table: u32,
    /// The text columns, joined by a line break in this order.
    pub text: Vec<u32>,
    pub chunking: Chunking,
    pub vectors: VectorSource,
    /// 0 for a lexical-only index.
    pub dim: u32,
    /// The embedding model the vectors come from, when declared.
    pub model: Option<String>,
    /// Columns kept per chunk so that conditions on them filter before the top k.
    pub filters: Vec<u32>,
    pub tenant: Option<u32>,
    /// A column naming the groups that may see the row: a JSON array of strings, or one name.
    pub acl: Option<u32>,
    pub analyzer: String,
}

impl RetrievalDef {
    /// The schema of the index's space.
    pub fn schema(&self, table: &TableDef) -> Result<crate::model::Schema> {
        use crate::model::{AttrType, Schema, StatsScope};
        let mut attrs = Vec::with_capacity(self.filters.len());
        for &c in &self.filters {
            let col = table.columns.get(c as usize).ok_or_else(|| corrupt(format!("retrieval index {}: no column {c}", self.name)))?;
            let ty = match col.ty {
                Type::Int | Type::Bool => AttrType::Int,
                Type::Text => AttrType::Text,
                _ => return Err(Error::Invalid(format!("retrieval index {}: FILTER column {} must be INTEGER, BOOLEAN or TEXT", self.name, col.name))),
            };
            attrs.push((col.name.clone(), ty));
        }
        Ok(Schema { dim: self.dim as usize, attrs, analyzer: self.analyzer.clone(), stats_scope: if self.tenant.is_some() { StatsScope::Tenant } else { StatsScope::Global } })
    }

    /// Whether a change of the row from `old` to `new` changes anything the index holds.
    pub fn reads(&self, column: u32) -> bool {
        self.text.contains(&column) || self.filters.contains(&column) || self.tenant == Some(column) || self.acl == Some(column) || self.vectors == VectorSource::Column(column)
    }
}

/// How far a generation of a retrieval index is filled from its table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fill {
    /// Every row is in it.
    Done,
    /// The rows up to this key are in it (none yet, for None), and every row written since
    /// the generation was created.
    After(Option<Vec<u8>>),
}

/// One generation of a retrieval index (E11): a retrieval definition with a space of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generation {
    /// The id of its definition and of its space.
    pub id: u32,
    /// Its number within the index: 1 for the one the index was created with.
    pub number: u32,
    pub fill: Fill,
    /// Rows of the table the filling has passed.
    pub rows: u64,
}

/// The generations of one retrieval index: the one that answers the index's queries and the
/// others, which receive the same writes (one being built, or the one before, kept to go back
/// to). An index that never had a second generation has no entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generations {
    /// The id of the generation that answers.
    pub serving: u32,
    /// The number the next generation gets.
    pub next: u32,
    /// By number.
    pub members: Vec<Generation>,
}

/// A view or a trigger: its text, read when it is needed.
#[derive(Debug, Serialize, Deserialize)]
pub struct ObjectDef {
    pub name: String,
    /// The table (or view) a trigger is on.
    #[serde(default)]
    pub table: String,
    /// Its place among the views, or among the triggers, in the order they were made.
    #[serde(default)]
    pub made: u32,
    pub sql: String,
    /// Not in the log and not in a checkpoint: gone when the file is closed.
    #[serde(skip)]
    pub temp: bool,
    #[serde(skip)]
    pub parsed: OnceLock<std::result::Result<Arc<Stmt>, String>>,
    /// The plans of a trigger's condition and of its statements.
    #[serde(skip)]
    pub kept: OnceLock<Box<[KeptPlan]>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectKind {
    View,
    Trigger,
    /// A number a program keeps in the file: `PRAGMA user_version`.
    Setting,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Arc<TableDef>>,
    pub views: BTreeMap<String, Arc<ObjectDef>>,
    pub triggers: BTreeMap<String, Arc<ObjectDef>>,
    pub settings: BTreeMap<String, i64>,
    /// Every retrieval definition, by its own name: the index's name for its first
    /// generation, `index#number` for the later ones.
    pub retrievals: BTreeMap<String, Arc<RetrievalDef>>,
    /// By index name.
    pub generations: BTreeMap<String, Generations>,
    pub next_id: u32,
    /// How many ids of temporary tables and indexes were given.
    pub temps: u32,
}

/// A catalog that the committed state, transactions and plans made by it share. Whoever
/// changes it gets a copy of its own (if others hold it), with a version no other one has.
#[derive(Clone, Debug, Default)]
pub struct SharedCatalog(Arc<(u64, Catalog)>);

impl SharedCatalog {
    /// Two with the same version say the same.
    pub fn version(&self) -> u64 {
        self.0 .0
    }
}

impl std::ops::Deref for SharedCatalog {
    type Target = Catalog;

    fn deref(&self) -> &Catalog {
        &self.0 .1
    }
}

impl std::ops::DerefMut for SharedCatalog {
    fn deref_mut(&mut self) -> &mut Catalog {
        static VERSIONS: AtomicU64 = AtomicU64::new(1);
        let (version, catalog) = Arc::make_mut(&mut self.0);
        *version = VERSIONS.fetch_add(1, Atomic::Relaxed);
        catalog
    }
}

impl Catalog {
    /// The table of this name, whatever the case it is written in.
    pub fn get(&self, name: &str) -> Option<&Arc<TableDef>> {
        self.tables.get(name).or_else(|| self.tables.values().find(|t| t.name.eq_ignore_ascii_case(name)))
    }

    pub fn by_id(&self, id: u32) -> Option<&Arc<TableDef>> {
        self.tables.values().find(|t| t.id == id)
    }

    /// The view of this name.
    pub fn view(&self, name: &str) -> Option<&Arc<ObjectDef>> {
        self.views.get(name).or_else(|| self.views.values().find(|v| v.name.eq_ignore_ascii_case(name)))
    }

    /// The trigger of this name.
    pub fn trigger(&self, name: &str) -> Option<&Arc<ObjectDef>> {
        self.triggers.get(name).or_else(|| self.triggers.values().find(|v| v.name.eq_ignore_ascii_case(name)))
    }

    /// The table that owns an index name (index names are unique in the database).
    pub fn index_owner(&self, name: &str) -> Option<(&Arc<TableDef>, &IndexDef)> {
        let found = |same: &dyn Fn(&str) -> bool| self.tables.values().find_map(|t| t.indexes.iter().find(|ix| same(&ix.name)).map(|ix| (t, ix)));
        found(&|n| n == name).or_else(|| found(&|n| n.eq_ignore_ascii_case(name)))
    }

    /// The retrieval indexes of a table.
    pub fn retrievals_of(&self, table: u32) -> impl Iterator<Item = &Arc<RetrievalDef>> {
        self.retrievals.values().filter(move |r| r.table == table)
    }

    pub fn add_retrieval(&mut self, def: RetrievalDef) {
        self.next_id = self.next_id.max(def.id + 1);
        self.retrievals.insert(def.name.clone(), Arc::new(def));
    }

    pub fn take_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// An id for a temporary table or an index of one.
    pub fn take_temp_id(&mut self) -> u32 {
        self.temps += 1;
        TEMP + self.temps - 1
    }

    pub fn retrieval_by_id(&self, id: u32) -> Option<&Arc<RetrievalDef>> {
        self.retrievals.values().find(|r| r.id == id)
    }

    /// The definition that answers the queries of the retrieval index `name`.
    pub fn serving(&self, name: &str) -> Option<&Arc<RetrievalDef>> {
        match self.generations.get(name) {
            Some(g) => self.retrieval_by_id(g.serving),
            None => self.retrievals.get(name).filter(|d| !d.name.contains('#')),
        }
    }

    /// The definition of generation `number` of the retrieval index `name`.
    pub fn generation(&self, name: &str, number: u32) -> Option<&Arc<RetrievalDef>> {
        match self.generations.get(name) {
            Some(g) => g.members.iter().find(|m| m.number == number).and_then(|m| self.retrieval_by_id(m.id)),
            None if number == 1 => self.serving(name),
            None => None,
        }
    }

    /// Of the definition `id`: its index's name, its generation, and whether it answers the
    /// index's queries. A definition outside any `Generations` is generation 1 of the index of
    /// its own name, filled and answering.
    pub fn place(&self, id: u32) -> Option<(String, Generation, bool)> {
        for (name, g) in &self.generations {
            if let Some(m) = g.members.iter().find(|m| m.id == id) {
                return Some((name.clone(), m.clone(), g.serving == id));
            }
        }
        self.retrieval_by_id(id).map(|d| (d.name.clone(), Generation { id, number: 1, fill: Fill::Done, rows: 0 }, true))
    }

    /// The names of the retrieval indexes, each once.
    pub fn index_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.generations.keys().cloned().collect();
        names.extend(self.retrievals.keys().filter(|n| !n.contains('#') && !self.generations.contains_key(*n)).cloned());
        names.sort();
        names
    }

    /// Every definition of the retrieval index `name`: the answering one first.
    pub fn definitions(&self, name: &str) -> Vec<Arc<RetrievalDef>> {
        match self.generations.get(name) {
            Some(g) => {
                let mut ids: Vec<u32> = g.members.iter().map(|m| m.id).collect();
                ids.sort_by_key(|&id| id != g.serving);
                ids.into_iter().filter_map(|id| self.retrieval_by_id(id).cloned()).collect()
            }
            None => self.serving(name).cloned().into_iter().collect(),
        }
    }

    /// Remove the definition `id`, and its place among its index's generations.
    pub fn forget_retrieval(&mut self, id: u32) {
        self.retrievals.retain(|_, r| r.id != id);
        for g in self.generations.values_mut() {
            g.members.retain(|m| m.id != id);
        }
        self.generations.retain(|_, g| !g.members.is_empty());
    }

    fn forget_retrievals_of(&mut self, table: u32) {
        let gone: Vec<u32> = self.retrievals.values().filter(|r| r.table == table).map(|r| r.id).collect();
        gone.into_iter().for_each(|id| self.forget_retrieval(id));
    }

    /// Apply one of the operations on generations to the catalog (the committed one, or a
    /// transaction's working copy).
    pub fn apply_generation(&mut self, op: &TableOp) {
        match op {
            TableOp::CreateGeneration { index, number, def } => {
                if !self.generations.contains_key(index) {
                    // the index's only definition so far is its generation 1
                    let Some(first) = self.retrievals.get(index).map(|d| d.id) else { return };
                    self.generations.insert(index.clone(), Generations { serving: first, next: 2, members: vec![Generation { id: first, number: 1, fill: Fill::Done, rows: 0 }] });
                }
                self.add_retrieval((**def).clone());
                let g = self.generations.get_mut(index).expect("inserted above");
                g.members.push(Generation { id: def.id, number: *number, fill: Fill::After(None), rows: 0 });
                g.next = g.next.max(number + 1);
            }
            TableOp::Filled { id, after, rows, done } => {
                for m in self.generations.values_mut().flat_map(|g| g.members.iter_mut()).filter(|m| m.id == *id) {
                    m.fill = if *done { Fill::Done } else { Fill::After(after.clone()) };
                    m.rows = *rows;
                }
            }
            TableOp::SwitchGeneration { index, id } => {
                if let Some(g) = self.generations.get_mut(index) {
                    if g.members.iter().any(|m| m.id == *id) {
                        g.serving = *id;
                    }
                }
            }
            TableOp::DropGeneration { id, .. } => self.forget_retrieval(*id),
            _ => {}
        }
    }

    fn replace(&mut self, def: TableDef) {
        self.tables.insert(def.name.clone(), Arc::new(def));
    }

    /// Change what is said of a table, its name too, as `TableOp::Declare` records it.
    fn declare(&mut self, id: u32, text: &str) -> Result<()> {
        let old = self.by_id(id).cloned().ok_or_else(|| corrupt(format!("no table {id}")))?;
        let mut def = (*old).clone();
        Declared::put_into(text, &mut def)?;
        self.tables.remove(&old.name);
        self.replace(def);
        Ok(())
    }

    /// The views, or the triggers, in the order they were made.
    pub fn objects(&self, kind: ObjectKind) -> Vec<Arc<ObjectDef>> {
        let mut out: Vec<Arc<ObjectDef>> = if kind == ObjectKind::View { self.views.values() } else { self.triggers.values() }.cloned().collect();
        out.sort_by_key(|o| o.made);
        out
    }

    /// The place the next one gets.
    pub fn next_object(&self, kind: ObjectKind) -> u32 {
        self.objects(kind).last().map_or(1, |o| o.made.saturating_add(1))
    }

    /// Set or remove a view, a trigger or a setting, as `TableOp::Object` records it.
    fn set_object(&mut self, kind: ObjectKind, name: &str, text: Option<&str>, temp: bool) -> Result<()> {
        let bad = |e: serde_json::Error| corrupt(format!("{kind:?} {name}: {e}"));
        let objects = match kind {
            ObjectKind::Setting => {
                match text {
                    Some(t) => self.settings.insert(name.to_string(), serde_json::from_str(t).map_err(bad)?),
                    None => self.settings.remove(name),
                };
                return Ok(());
            }
            ObjectKind::View => &mut self.views,
            ObjectKind::Trigger => &mut self.triggers,
        };
        match text {
            Some(t) => {
                let mut def: ObjectDef = serde_json::from_str(t).map_err(bad)?;
                def.temp = temp;
                objects.insert(name.to_string(), Arc::new(def));
            }
            None => {
                objects.remove(name);
            }
        }
        Ok(())
    }

    /// What a checkpoint writes of it that the tables' definitions do not hold: nothing for a
    /// database that uses none of it.
    pub fn schema_meta(&self) -> SchemaMeta {
        let object = |kind: ObjectKind| move |(n, d): (&String, &Arc<ObjectDef>)| (kind, n.clone(), serde_json::to_string(&**d).expect("in-memory serialization cannot fail"));
        let mut objects: Vec<(ObjectKind, String, String)> = self.views.iter().filter(|(_, v)| !v.temp).map(object(ObjectKind::View)).collect();
        objects.extend(self.triggers.iter().filter(|(_, v)| !v.temp).map(object(ObjectKind::Trigger)));
        objects.extend(self.settings.iter().map(|(n, v)| (ObjectKind::Setting, n.clone(), v.to_string())));
        let tables = self.tables.values().filter(|t| !t.is_temp());
        SchemaMeta {
            new_types: tables.clone().any(|t| t.columns.iter().any(|c| c.ty.mixed())),
            tables: tables.filter(|t| Declared::is_needed(t)).map(|t| (t.id, Declared::of(t).text())).collect(),
            objects,
        }
    }

    pub fn set_schema_meta(&mut self, meta: SchemaMeta) -> Result<()> {
        for (id, text) in meta.tables {
            self.declare(id, &text)?;
        }
        for (kind, name, text) in meta.objects {
            self.set_object(kind, &name, Some(&text), false)?;
        }
        Ok(())
    }
}

/// What the tables declare, the views, the triggers and the settings, in a checkpoint.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SchemaMeta {
    /// Columns have types that a version before this section does not know.
    new_types: bool,
    tables: Vec<(u32, String)>,
    objects: Vec<(ObjectKind, String, String)>,
}

impl SchemaMeta {
    pub fn is_empty(&self) -> bool {
        !self.new_types && self.tables.is_empty() && self.objects.is_empty()
    }
}

/// One logged change to the tables. A commit holds one of these for every row it writes, so
/// the kinds that carry a whole definition keep it apart (in the log a box is what it holds).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TableOp {
    CreateTable(Box<TableDef>),
    DropTable(u32),
    CreateIndex { table: u32, index: IndexDef },
    DropIndex { table: u32, index: u32 },
    AddColumn { table: u32, column: Box<ColumnDef> },
    /// Insert the row or replace the one with this key.
    Put { table: u32, key: Vec<u8>, row: Vec<u8> },
    Delete { table: u32, key: Vec<u8> },
    /// A retrieval index over a table (E8); the state creates its space.
    CreateRetrieval(Box<RetrievalDef>),
    /// By id; the state drops its space.
    DropRetrieval(u32),
    /// A new generation of the retrieval index `index` (E11): an empty space that receives
    /// every write from now on and is filled from the table in the background.
    CreateGeneration { index: String, number: u32, def: Box<RetrievalDef> },
    /// The rows of the table up to `after` are in the generation `id`; `done`: all of them.
    Filled { id: u32, after: Option<Vec<u8>>, rows: u64, done: bool },
    /// The generation `id` answers the queries of `index` from this commit on.
    SwitchGeneration { index: String, id: u32 },
    /// The generation `id` of `index` is dropped with its space.
    DropGeneration { index: String, id: u32 },
    /// What the table declares from now on beside its columns, its key and its indexes, and
    /// the names of it and of its columns (`Declared`, as JSON).
    Declare { table: u32, text: String },
    /// A view or a trigger (`ObjectDef`, as JSON) or a setting (a number); None removes it.
    Object { kind: ObjectKind, name: String, text: Option<String> },
    /// The same of a temporary one: it is applied and not logged.
    TempObject { kind: ObjectKind, name: String, text: Option<String> },
    /// The number the table's next row gets (`UPDATE sqlite_sequence`), or with `at_least`
    /// the lowest it may get: rows with AUTOINCREMENT numbers came and went in one
    /// transaction.
    NextRow { table: u32, next: i64, at_least: bool },
}

impl TableOp {
    /// Whether it is about something temporary: applied, never logged.
    pub fn is_temp(&self) -> bool {
        match self {
            TableOp::CreateTable(def) => def.is_temp(),
            TableOp::DropTable(id) => *id >= TEMP,
            TableOp::CreateIndex { table, .. } | TableOp::DropIndex { table, .. } | TableOp::AddColumn { table, .. } | TableOp::Put { table, .. } | TableOp::Delete { table, .. } | TableOp::Declare { table, .. } | TableOp::NextRow { table, .. } => *table >= TEMP,
            TableOp::TempObject { .. } => true,
            _ => false,
        }
    }
}

// ---- the committed tables ----

struct TableData {
    rows: DiskMap,
    indexes: FastMap<u32, DiskMap>,
    count: u64,
    /// The number the next row gets: one more than the highest there is, or with
    /// AUTOINCREMENT than the highest there ever was. 0: not known, the rows say it.
    next_rowid: i64,
}

impl TableData {
    /// The highest row number in the table.
    fn top(&self) -> Result<Option<i64>> {
        let mut top = None;
        self.rows.scan_dir(Bound::Unbounded, Bound::Unbounded, true, &mut |k, _| {
            top = key_int(k);
            Ok(false)
        })?;
        Ok(top)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct TablesMeta {
    next_id: u32,
    tables: Vec<TableMeta>,
}

/// What a checkpoint records beside `TablesMeta`.
#[derive(Default, Serialize, Deserialize)]
pub struct VectorsMeta {
    /// The vectors of each table that keeps them apart.
    tables: Vec<(u32, Vec<ArrayMeta>)>,
    /// The retrieval spaces whose vectors are those of their table's rows, and the numbers
    /// these have there.
    pub spaces: Vec<(u32, PagedMeta)>,
}

#[derive(Serialize, Deserialize)]
struct TableMeta {
    def: TableDef,
    rows: MapMeta,
    indexes: Vec<(u32, MapMeta)>,
    count: u64,
    next_rowid: i64,
}

/// The temporary tables, views and triggers of a state (`Tables::take_temps`).
pub struct Temps {
    tables: Vec<Arc<TableDef>>,
    data: Vec<(u32, TableData)>,
    views: Vec<(String, Arc<ObjectDef>)>,
    triggers: Vec<(String, Arc<ObjectDef>)>,
    temps: u32,
}

pub struct Tables {
    pub catalog: SharedCatalog,
    /// The tables of `catalog` by their numbers, as of the version of it they were taken
    /// from: a commit asks for the table of every row it writes. (The catalog has them by
    /// name, and looked through all of them for a number.)
    ids: (u64, FastMap<u32, Arc<TableDef>>),
    data: FastMap<u32, TableData>,
    /// The tables whose index entries the commit that is being applied brought with it
    /// (`take_entries`): its rows leave their indexes as they are.
    handed: Vec<u32>,
    /// How many times a commit's index entries were taken for a table.
    pub taken: u64,
    /// Maps of dropped tables and indexes, released by the next checkpoint.
    dropped: Vec<DiskMap>,
    store: Arc<Store>,
    keep: bool,
    /// Write long rows as before E14 (`DiskMap::whole`): for tests.
    pub whole_rows: bool,
}

fn corrupt(what: impl Into<String>) -> Error {
    Error::Corrupt("tables".into(), what.into())
}

impl Tables {
    pub fn new(store: Arc<Store>, keep: bool) -> Self {
        Tables { catalog: SharedCatalog::default(), ids: (u64::MAX, FastMap::default()), data: FastMap::default(), handed: Vec::new(), taken: 0, dropped: Vec::new(), store, keep, whole_rows: false }
    }

    pub fn restore(store: Arc<Store>, meta: TablesMeta, vectors: VectorsMeta, keep: bool) -> Result<Self> {
        let mut t = Tables::new(store.clone(), keep);
        t.catalog.next_id = meta.next_id;
        for m in meta.tables {
            let data = TableData {
                rows: DiskMap::restore(store.clone(), &m.rows, keep),
                indexes: m.indexes.iter().map(|(id, im)| (*id, DiskMap::restore(store.clone(), im, keep))).collect(),
                count: m.count,
                next_rowid: m.next_rowid,
            };
            t.data.insert(m.def.id, data);
            t.catalog.replace(m.def);
        }
        for (table, arrays) in vectors.tables {
            let data = t.data.get_mut(&table).ok_or_else(|| corrupt(format!("vectors of the table {table}, which is not there")))?;
            data.rows.vectors = Some(Arrays::restore(store.clone(), arrays, keep)?);
        }
        Ok(t)
    }

    /// Whether a lasting table keeps its vectors apart, so that the snapshot has to say where.
    pub fn keeps_vectors_apart(&self) -> bool {
        self.data.iter().any(|(id, d)| *id < TEMP && d.rows.vectors.is_some())
    }

    /// Only after `checkpoint`.
    pub fn vectors_meta(&self, spaces: Vec<(u32, PagedMeta)>) -> Result<VectorsMeta> {
        let lasting = self.catalog.tables.values().filter(|t| !t.is_temp());
        let tables = lasting.filter_map(|t| Some((t.id, self.data.get(&t.id)?.rows.vectors.as_ref()?))).map(|(id, v)| Ok((id, v.meta()?)));
        Ok(VectorsMeta { tables: tables.collect::<Result<_>>()?, spaces })
    }

    /// Whether a table has vectors in its rows still, as the versions before 0.14.0 wrote
    /// them.
    pub fn vectors_in_rows(&self) -> bool {
        self.catalog.tables.values().any(|t| !t.is_temp() && t.has_vectors() && self.data.get(&t.id).is_some_and(|d| d.rows.vectors.is_none()))
    }

    /// `DiskMap::set_vectors_apart` for every table.
    pub fn set_vectors_apart(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for def in self.catalog.tables.values().filter(|t| !t.is_temp() && t.has_vectors()) {
            if let Some(data) = self.data.get_mut(&def.id) {
                data.rows.set_vectors_apart(cp)?;
            }
        }
        Ok(())
    }

    /// `DiskMap::pack_vectors` for every table: what moved, by table.
    pub fn pack_vectors(&mut self) -> Result<Vec<(u32, HashMap<(u32, u32), u32>)>> {
        let mut out = Vec::new();
        for (id, data) in self.data.iter_mut().filter(|(id, _)| **id < TEMP) {
            let moved = data.rows.pack_vectors()?;
            if !moved.is_empty() {
                out.push((*id, moved));
            }
        }
        Ok(out)
    }

    /// Whether every vector of the column lies apart under a number, so that a retrieval
    /// index over it needs to keep no more than the numbers.
    pub fn is_apart(&self, table: u32, column: u32) -> bool {
        let Some(c) = self.catalog.by_id(table).and_then(|t| t.columns.get(column as usize)) else { return false };
        // (a column added with a default has a vector in rows that do not say so)
        matches!(c.ty, Type::Vector(n) if Arrays::takes(n as usize)) && c.default.is_none() && self.data.get(&table).is_some_and(|d| d.rows.vectors.is_some())
    }

    /// The vectors of a column that `is_apart`, for an index over it.
    pub fn share(&mut self, table: u32, column: u32) -> Option<Shared> {
        if !self.is_apart(table, column) {
            return None;
        }
        let Type::Vector(dim) = self.catalog.by_id(table)?.columns.get(column as usize)?.ty else { return None };
        Some(self.data.get_mut(&table)?.rows.vectors.as_mut()?.share(dim))
    }

    /// The number of the vector in this column of the row, if it has one there.
    pub fn vector_number(&self, table: u32, key: &[u8], column: u32) -> Result<Option<u32>> {
        let Some(data) = self.data.get(&table) else { return Ok(None) };
        Ok(data.rows.apart(key)?.iter().find(|r| r.0 == column as usize).map(|r| r.2))
    }

    /// Hold the indexes of the tables against their rows (every row that belongs in one has
    /// its entry there, and the index holds no other), and their vectors.
    pub fn check(&self) -> Result<()> {
        for def in self.catalog.tables.values() {
            let Some(data) = self.data.get(&def.id) else { continue };
            // every index holds the entry of each row, and no other
            if !def.indexes.is_empty() {
                let want = def.index_width(def.indexes.iter());
                let maps = def.indexes.iter().map(|ix| data.indexes.get(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))).collect::<Result<Vec<_>>>()?;
                let mut entries = vec![0u64; maps.len()];
                let mut without = None;
                data.rows.scan(Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
                    let row = def.decode_ref(&r, want)?;
                    for (i, ix) in def.indexes.iter().enumerate() {
                        let Some(entry) = def.index_key(ix, &row, k)? else { continue };
                        entries[i] += 1;
                        if maps[i].with(&entry, |_| Ok(()))?.is_none() {
                            without = Some(i);
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                let wrong = |i: usize, what: String| Error::Corrupt(format!("index {} of table {}", def.indexes[i].name, def.name), what);
                if let Some(i) = without {
                    return Err(wrong(i, "a row of the table has no entry in it".into()));
                }
                for (i, map) in maps.iter().enumerate() {
                    let mut held = 0u64;
                    map.scan(Bound::Unbounded, Bound::Unbounded, &mut |_, _| {
                        held += 1;
                        Ok(true)
                    })?;
                    if held != entries[i] {
                        return Err(wrong(i, format!("{held} entries for {} rows that have one", entries[i])));
                    }
                }
            }
            let rows = &data.rows;
            let Some(vectors) = &rows.vectors else { continue };
            let mut refs = Vec::new();
            rows.scan(Bound::Unbounded, Bound::Unbounded, &mut |_, r| {
                refs.extend(r.apart()?.iter().map(|&(_, dim, n)| (dim, n)));
                Ok(true)
            })?;
            vectors.check(refs.into_iter()).map_err(|e| Error::Corrupt(format!("the vectors of table {}", def.name), e))?;
        }
        Ok(())
    }

    /// Take out the temporary tables, views and triggers: what a state built anew from a
    /// newer checkpoint (another process wrote it) gets of this one, which no checkpoint
    /// and no log holds (see `put_temps`).
    pub fn take_temps(&mut self) -> Temps {
        let tables: Vec<Arc<TableDef>> = self.catalog.tables.values().filter(|t| t.is_temp()).cloned().collect();
        for t in &tables {
            self.catalog.tables.remove(&t.name);
        }
        let ids: Vec<u32> = self.data.keys().copied().filter(|id| *id >= TEMP).collect();
        let data = ids.into_iter().filter_map(|id| self.data.remove(&id).map(|d| (id, d))).collect();
        let take = |objects: &mut BTreeMap<String, Arc<ObjectDef>>| {
            let names: Vec<String> = objects.iter().filter(|(_, o)| o.temp).map(|(n, _)| n.clone()).collect();
            names.into_iter().filter_map(|n| objects.remove(&n).map(|o| (n, o))).collect::<Vec<_>>()
        };
        let views = take(&mut self.catalog.views);
        let triggers = take(&mut self.catalog.triggers);
        Temps { tables, data, views, triggers, temps: self.catalog.temps }
    }

    pub fn put_temps(&mut self, t: Temps) {
        for def in t.tables {
            self.catalog.tables.insert(def.name.clone(), def);
        }
        self.data.extend(t.data);
        self.catalog.views.extend(t.views);
        self.catalog.triggers.extend(t.triggers);
        self.catalog.temps = self.catalog.temps.max(t.temps);
    }

    /// `DiskMap::rest_only` for every table and index.
    pub fn rest_only(&mut self, cp: &mut Checkpoint<'_>) -> Result<u64> {
        let mut changed = 0;
        for data in self.data.values_mut() {
            changed += data.rows.rest_only(cp)?;
            for map in data.indexes.values_mut() {
                changed += map.rest_only(cp)?;
            }
        }
        Ok(changed)
    }

    /// Write every changed leaf through the checkpoint, release what was dropped, and return
    /// what the checkpoint records.
    pub fn checkpoint(&mut self, cp: &mut Checkpoint<'_>) -> Result<TablesMeta> {
        for mut map in self.dropped.drain(..) {
            map.release(cp)?;
        }
        let mut tables = Vec::with_capacity(self.data.len());
        for def in self.catalog.tables.values().filter(|t| !t.is_temp()) {
            let data = self.data.get_mut(&def.id).ok_or_else(|| corrupt(format!("table {} has no data", def.name)))?;
            data.rows.whole = self.whole_rows;
            data.rows.flush(cp)?;
            let mut indexes = Vec::with_capacity(def.indexes.len());
            for ix in &def.indexes {
                let map = data.indexes.get_mut(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))?;
                map.flush(cp)?;
                indexes.push((ix.id, map.meta()));
            }
            tables.push(TableMeta { def: (**def).clone(), rows: data.rows.meta(), indexes, count: data.count, next_rowid: data.next_rowid });
        }
        Ok(TablesMeta { next_id: self.catalog.next_id, tables })
    }

    /// Where the tables' bytes in the file are, as of the last checkpoint: (what, bytes,
    /// items).
    pub fn storage(&self) -> Result<Vec<(String, u64, u64)>> {
        let mut out = Vec::new();
        for def in self.catalog.tables.values() {
            let Some(data) = self.data.get(&def.id) else { continue };
            let (pages, entries, blobs) = data.rows.storage()?;
            out.push((format!("table {}: rows", def.name), pages * PAGE as u64, entries));
            if blobs > 0 {
                out.push((format!("table {}: what long rows keep beside their leaf", def.name), blobs, 0));
            }
            if let Some((pages, vectors)) = data.rows.vectors.as_ref().map(Arrays::storage).filter(|s| s.1 > 0) {
                out.push((format!("table {}: vectors", def.name), pages * PAGE as u64, vectors));
            }
            for ix in &def.indexes {
                if let Some(map) = data.indexes.get(&ix.id) {
                    let (pages, entries, _) = map.storage()?;
                    out.push((format!("table {}: index {}", def.name, ix.name), pages * PAGE as u64, entries));
                }
            }
        }
        Ok(out)
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        for d in self.data.values_mut() {
            d.rows.set_keep(keep);
            d.indexes.values_mut().for_each(|m| m.set_keep(keep));
        }
    }

    fn maps(&self) -> impl Iterator<Item = &DiskMap> {
        self.data.values().flat_map(|d| std::iter::once(&d.rows).chain(d.indexes.values()))
    }

    pub fn resident_bytes(&self) -> usize {
        self.maps().map(DiskMap::resident_bytes).sum()
    }

    /// Bytes only a checkpoint can drop: the maps' deltas (and, under a budget, their dirty
    /// pages, which the deltas become only at a checkpoint).
    pub fn dirty_bytes(&self) -> usize {
        // (a checkpoint drops nothing of a temporary table)
        self.data.iter().filter(|(id, _)| **id < TEMP).flat_map(|(_, d)| std::iter::once(&d.rows).chain(d.indexes.values())).map(DiskMap::delta_bytes).sum()
    }

    pub fn rows(&self, table: u32) -> u64 {
        self.data.get(&table).map_or(0, |d| d.count)
    }

    fn data_mut(&mut self, table: u32) -> Result<(Arc<TableDef>, &mut TableData)> {
        if self.ids.0 != self.catalog.version() {
            self.ids = (self.catalog.version(), self.catalog.tables.values().map(|t| (t.id, t.clone())).collect());
        }
        let def = self.ids.1.get(&table).cloned().ok_or_else(|| corrupt(format!("no table {table}")))?;
        let data = self.data.get_mut(&table).ok_or_else(|| corrupt(format!("table {} has no data", def.name)))?;
        Ok((def, data))
    }

    /// `apply` of an operation the caller has no more use for (a commit applies what it
    /// logged): the key and the row of a put go into the table as they are, where `apply`
    /// copies them.
    pub fn apply_owned(&mut self, op: TableOp) -> Result<()> {
        match op {
            TableOp::Put { table, key, row } => self.put_one(table, Cow::Owned(key), Cow::Owned(row)),
            op => self.apply(&op),
        }
    }

    /// Take the index entries a transaction worked out for its rows (`Entries`), before the
    /// rows of its commit are applied: they are what applying the rows would work out of
    /// each of them again, one entry at a time. `entries_taken` when the rows are applied.
    pub fn take_entries(&mut self, entries: Entries) -> Result<()> {
        for (table, indexes) in entries.0 {
            let Some(data) = self.data.get_mut(&table) else { continue };
            if !indexes.iter().all(|(index, _)| data.indexes.contains_key(index)) {
                continue;
            }
            for (index, changes) in indexes {
                if let Err(e) = data.indexes.get_mut(&index).expect("looked at above").take(changes) {
                    self.handed.clear();
                    return Err(e);
                }
            }
            self.handed.push(table);
            self.taken += 1;
        }
        Ok(())
    }

    pub fn entries_taken(&mut self) {
        self.handed.clear();
    }

    /// Whether an index holds the entry of the row that was put, and not the one of the row
    /// that was there: what is asked of entries that were handed on (`take_entries`), where
    /// debug assertions are on.
    fn handed_right(def: &TableDef, ix: &IndexDef, map: &DiskMap, old: &Option<Vec<u8>>, new: &Option<Vec<u8>>) -> bool {
        let there = |k: &Vec<u8>| map.with(k, |_| Ok(())).is_ok_and(|e| e.is_some());
        let right = new.as_ref().is_none_or(there) && (old == new || !old.as_ref().is_some_and(there));
        if !right {
            eprintln!("index {} of {}: the entries a transaction handed on are not those of its rows ({old:?} -> {new:?})", ix.name, def.name);
        }
        right
    }

    fn put_one(&mut self, table: u32, key: Cow<'_, [u8]>, row: Cow<'_, [u8]>) -> Result<()> {
        let handed = self.handed.contains(&table);
        let (def, data) = self.data_mut(table)?;
        // (handed entries are worked out all the same where they are looked at)
        let derive = !def.indexes.is_empty() && (!handed || cfg!(debug_assertions));
        let want = if derive { def.index_width(def.indexes.iter()) } else { 0 };
        // (a row above every other is not looked for: rows loaded in the order of their
        // numbers; see `View::above_all`)
        let above = def.int_key() && !def.more.autoincrement && data.next_rowid != 0 && key_int(&key).is_some_and(|k| k >= data.next_rowid);
        debug_assert!(!above || data.rows.with(&key, |_| Ok(()))?.is_none(), "a row of {} at or above its next number {}", def.name, data.next_rowid);
        let old = if above { None } else { data.rows.with(&key, |r| if derive { def.decode_ref(&r, want) } else { Ok(Vec::new()) })? };
        if derive {
            let new = def.decode(&row, want)?;
            for ix in &def.indexes {
                let map = data.indexes.get_mut(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))?;
                let new_key = def.index_key(ix, &new, &key)?;
                let old_key = match &old {
                    Some(old) => def.index_key(ix, old, &key)?,
                    None => None,
                };
                if handed {
                    debug_assert!(Self::handed_right(&def, ix, map, &old_key, &new_key));
                    continue;
                }
                if old.is_some() {
                    if old_key == new_key {
                        continue;
                    }
                    if let Some(k) = old_key {
                        map.delete(k);
                    }
                }
                if let Some(k) = new_key {
                    map.put(k, Vec::new());
                }
            }
        }
        if old.is_none() {
            data.count += 1;
        }
        if def.int_key() {
            if let Some(k) = key_int(&key) {
                let known = if data.next_rowid == 0 { data.top()?.map(|t| t.saturating_add(1)) } else { Some(data.next_rowid) };
                let after = k.saturating_add(1);
                data.next_rowid = known.map_or(after, |n| n.max(after)).max(if def.more.autoincrement { 1 } else { i64::MIN });
            }
        }
        match (key, row) {
            (Cow::Owned(key), Cow::Owned(row)) if data.rows.vectors.is_none() => data.rows.put(key, row),
            (key, row) => data.rows.put_row(key.into_owned(), &row)?,
        }
        Ok(())
    }

    /// Apply one committed change: the same derivation at commit, on replay and on a replica.
    pub fn apply(&mut self, op: &TableOp) -> Result<()> {
        match op {
            TableOp::CreateTable(def) => {
                let mut data = TableData { rows: DiskMap::new(self.store.clone(), self.keep), indexes: FastMap::default(), count: 0, next_rowid: 0 };
                if def.has_vectors() && !def.is_temp() && !self.whole_rows {
                    data.rows.vectors = Some(Arrays::new(self.store.clone(), self.keep));
                }
                for ix in &def.indexes {
                    data.indexes.insert(ix.id, DiskMap::new(self.store.clone(), self.keep));
                }
                self.seen_id(def.indexes.iter().map(|ix| ix.id).max().unwrap_or(0).max(def.id));
                self.data.insert(def.id, data);
                self.catalog.replace((**def).clone());
            }
            TableOp::DropTable(id) => {
                let def = self.catalog.by_id(*id).cloned().ok_or_else(|| corrupt(format!("no table {id}")))?;
                self.catalog.tables.remove(&def.name);
                self.catalog.forget_retrievals_of(*id);
                if let Some(data) = self.data.remove(id) {
                    self.dropped.push(data.rows);
                    self.dropped.extend(data.indexes.into_values());
                }
            }
            TableOp::CreateIndex { table, index } => {
                let (store, keep) = (self.store.clone(), self.keep);
                let (def, data) = self.data_mut(*table)?;
                let mut map = DiskMap::new(store, keep);
                let want = def.index_width(std::iter::once(index));
                let mut keys = Vec::new();
                data.rows.scan(Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
                    keys.extend(def.index_key(index, &def.decode_ref(&r, want)?, k)?);
                    Ok(true)
                })?;
                for k in keys {
                    map.put(k, Vec::new());
                }
                data.indexes.insert(index.id, map);
                let mut new = (*def).clone();
                new.indexes.push(index.clone());
                self.seen_id(index.id);
                self.catalog.replace(new);
            }
            TableOp::DropIndex { table, index } => {
                let (def, data) = self.data_mut(*table)?;
                let gone = data.indexes.remove(index);
                let mut new = (*def).clone();
                new.forget_index(*index);
                self.dropped.extend(gone);
                self.catalog.replace(new);
            }
            TableOp::AddColumn { table, column } => {
                let (store, keep, before) = (self.store.clone(), self.keep, self.whole_rows);
                let (def, data) = self.data_mut(*table)?;
                let mut new = (*def).clone();
                new.columns.push((**column).clone());
                if new.has_vectors() && !def.has_vectors() && !def.is_temp() && !before {
                    // (its rows have no vector yet)
                    data.rows.vectors.get_or_insert_with(|| Arrays::new(store, keep));
                }
                self.catalog.replace(new);
            }
            TableOp::Put { table, key, row } => self.put_one(*table, Cow::Borrowed(key), Cow::Borrowed(row))?,
            TableOp::Delete { table, key } => {
                let handed = self.handed.contains(table);
                let (def, data) = self.data_mut(*table)?;
                let derive = !def.indexes.is_empty() && (!handed || cfg!(debug_assertions));
                let want = if derive { def.index_width(def.indexes.iter()) } else { 0 };
                let Some(old) = data.rows.with(key, |r| if derive { def.decode_ref(&r, want) } else { Ok(Vec::new()) })? else { return Ok(()) };
                if derive {
                    for ix in &def.indexes {
                        let map = data.indexes.get_mut(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))?;
                        let old_key = def.index_key(ix, &old, key)?;
                        if handed {
                            debug_assert!(Self::handed_right(&def, ix, map, &old_key, &None));
                        } else if let Some(k) = old_key {
                            map.delete(k);
                        }
                    }
                }
                if !def.more.autoincrement && key_int(key).is_some_and(|k| k.saturating_add(1) >= data.next_rowid) {
                    data.next_rowid = 0;
                }
                data.count -= 1;
                data.rows.delete_row(key.clone())?;
            }
            TableOp::CreateRetrieval(def) => self.catalog.add_retrieval((**def).clone()),
            TableOp::DropRetrieval(id) => self.catalog.forget_retrieval(*id),
            TableOp::CreateGeneration { .. } | TableOp::Filled { .. } | TableOp::SwitchGeneration { .. } | TableOp::DropGeneration { .. } => self.catalog.apply_generation(op),
            TableOp::Declare { table, text } => self.catalog.declare(*table, text)?,
            TableOp::Object { kind, name, text } => self.catalog.set_object(*kind, name, text.as_deref(), false)?,
            TableOp::TempObject { kind, name, text } => self.catalog.set_object(*kind, name, text.as_deref(), true)?,
            TableOp::NextRow { table, next, at_least } => {
                let data = self.data_mut(*table)?.1;
                data.next_rowid = if *at_least { data.next_rowid.max(*next) } else { *next };
            }
        }
        Ok(())
    }

    /// The ids up to this one are taken.
    fn seen_id(&mut self, id: u32) {
        if id >= TEMP {
            if self.catalog.temps < id - TEMP + 1 {
                self.catalog.temps = id - TEMP + 1;
            }
        } else if self.catalog.next_id < id + 1 {
            self.catalog.next_id = id + 1;
        }
    }

    /// Write the rows again that still hold values of dropped columns, without them
    /// (`VACUUM`). What a reader sees stays the same, so nothing of it is logged: it is in
    /// the file with the checkpoint that follows.
    pub fn purge(&mut self) -> Result<bool> {
        let stale: Vec<Arc<TableDef>> = self.catalog.tables.values().filter(|t| t.columns.iter().any(|c| c.more.stale)).cloned().collect();
        for def in &stale {
            let data = self.data.get_mut(&def.id).ok_or_else(|| corrupt(format!("table {} has no data", def.name)))?;
            let mut rows = Vec::new();
            data.rows.scan(Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
                let mut row = decode_row_with(&r.stored()?, usize::MAX, r.vectors).ok_or_else(|| r.undecodable(&format!("table {}", def.name)))?;
                let held = row.iter().zip(&def.columns).any(|(v, c)| c.gone() && !v.is_null());
                if held {
                    row.iter_mut().zip(&def.columns).filter(|(_, c)| c.gone()).for_each(|(v, _)| *v = Value::Null);
                    rows.push((k.to_vec(), encode_row(&row)));
                }
                Ok(true)
            })?;
            for (k, r) in rows {
                data.rows.put_row(k, &r)?;
            }
            let mut new = (**def).clone();
            new.columns.iter_mut().for_each(|c| c.more.stale = false);
            self.catalog.replace(new);
        }
        Ok(!stale.is_empty())
    }
}

// ---- a transaction's uncommitted changes ----

/// What a transaction knows of the number a table's next row gets.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Next {
    /// What the committed table says.
    #[default]
    Base,
    /// This, or what the committed table says if that is more.
    AtLeast(i64),
    Exactly(i64),
    /// The highest row may have gone: the rows say it.
    Unknown,
}

#[derive(Default)]
struct OverlayTable {
    rows: Delta,
    /// Per index: entries added (Some) or hidden (None) relative to the committed index.
    indexes: FastMap<u32, Delta>,
    next: Next,
    count: i64,
}

enum Undo {
    Row { table: u32, key: Vec<u8>, prev: Option<Option<Vec<u8>>> },
    /// The row with the last key of all the transaction's rows of the table was put there:
    /// one that came after every other, which is taken back without a copy of its key.
    Last { table: u32 },
    Index { table: u32, index: u32, key: Vec<u8>, prev: Option<Option<Vec<u8>>> },
    Counters { table: u32, next: Next, count: i64 },
    /// The changes of a table that was dropped, or of an index.
    Table { table: u32, prev: Option<Box<OverlayTable>> },
    Entries { table: u32, index: u32, prev: Option<Delta> },
}

/// A row that refers to another one that has to be there by the end of the transaction: the
/// table, which of its references, and the values.
#[derive(Clone, Debug, PartialEq)]
pub struct Owed {
    pub table: u32,
    pub reference: usize,
    pub values: Vec<Value>,
}

/// The index entries a transaction worked out for the rows it wrote, which its own
/// statements read: per table and index, those its rows add (Some) and those they take away
/// (None). The commit of that transaction hands them to the tables of its own process as
/// they are (`Tables::take_entries`). What is logged is the rows alone, and whoever reads
/// the log works the entries out of them (`Tables::apply`): so did the commit itself, a
/// second time for every row, which was two fifths of the time of loading rows into a table
/// with two indexes.
#[derive(Default)]
pub struct Entries(Vec<(u32, Vec<(u32, Delta)>)>);

impl Entries {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A place in a transaction that can be gone back to: the start of a statement, or a
/// savepoint.
pub struct Mark {
    undo: usize,
    ddl: usize,
    owed: usize,
    /// None where the catalog did not change since.
    catalog: Option<SharedCatalog>,
}

pub struct Overlay {
    /// The catalog as this transaction sees it.
    pub catalog: SharedCatalog,
    ddl: Vec<TableOp>,
    tables: FastMap<u32, OverlayTable>,
    /// How to take back the changes since the statement in progress began, or since the
    /// first savepoint that is open.
    undo: Vec<Undo>,
    /// Savepoints that are open: what was changed since the first has to be known.
    pub savepoints: usize,
    /// The references checked when the transaction ends.
    pub owed: Vec<Owed>,
    /// What becomes of a statement that failed, when it is not simply taken back: its rows
    /// so far stay (`Fail`), or the whole transaction is taken back (`Rollback`).
    pub after: Option<OnFail>,
}

impl Overlay {
    pub fn new(catalog: SharedCatalog) -> Self {
        Overlay { catalog, ddl: Vec::new(), tables: FastMap::default(), undo: Vec::new(), savepoints: 0, owed: Vec::new(), after: None }
    }

    /// This place in the transaction; with the catalog, if what follows may change it.
    pub fn mark(&mut self, catalog: bool) -> Mark {
        if self.savepoints == 0 {
            self.undo.clear();
        }
        Mark { undo: self.undo.len(), ddl: self.ddl.len(), owed: self.owed.len(), catalog: catalog.then(|| self.catalog.clone()) }
    }

    pub fn is_empty(&self) -> bool {
        self.ddl.is_empty() && self.tables.values().all(|t| t.rows.is_empty())
    }

    /// Take back what was changed since `mark`.
    pub fn back_to(&mut self, mark: &Mark) {
        if let Some(c) = &mark.catalog {
            self.catalog = c.clone();
        }
        self.ddl.truncate(mark.ddl);
        self.owed.truncate(mark.owed);
        while self.undo.len() > mark.undo {
            match self.undo.pop().expect("counted above") {
                Undo::Row { table, key, prev } => {
                    if let Some(t) = self.tables.get_mut(&table) {
                        match prev {
                            Some(v) => t.rows.insert(key, v),
                            None => t.rows.remove(&key),
                        };
                    }
                }
                Undo::Last { table } => {
                    if let Some(t) = self.tables.get_mut(&table) {
                        t.rows.pop_last();
                    }
                }
                Undo::Index { table, index, key, prev } => {
                    if let Some(m) = self.tables.get_mut(&table).and_then(|t| t.indexes.get_mut(&index)) {
                        match prev {
                            Some(v) => m.insert(key, v),
                            None => m.remove(&key),
                        };
                    }
                }
                Undo::Counters { table, next, count } => {
                    if let Some(t) = self.tables.get_mut(&table) {
                        t.next = next;
                        t.count = count;
                    }
                }
                Undo::Table { table, prev } => {
                    match prev {
                        Some(t) => self.tables.insert(table, *t),
                        None => self.tables.remove(&table),
                    };
                }
                Undo::Entries { table, index, prev } => {
                    let t = self.tables.entry(table).or_default();
                    match prev {
                        Some(m) => t.indexes.insert(index, m),
                        None => t.indexes.remove(&index),
                    };
                }
            }
        }
    }

    fn index_change(t: &mut OverlayTable, undo: &mut Vec<Undo>, table: u32, index: u32, key: Vec<u8>, value: Option<Vec<u8>>) {
        let prev = t.indexes.entry(index).or_default().insert(key.clone(), value);
        undo.push(Undo::Index { table, index, key, prev });
    }

    /// One row more (`count` 1), one less (-1) or the same number, under this row number.
    fn counters(t: &mut OverlayTable, undo: &mut Vec<Undo>, def: &TableDef, count: i64, key: &[u8]) {
        undo.push(Undo::Counters { table: def.id, next: t.next, count: t.count });
        t.count += count;
        let Some(after) = def.int_key().then(|| key_int(key)).flatten().map(|k| k.saturating_add(1)) else { return };
        t.next = match t.next {
            Next::Base if count >= 0 => Next::AtLeast(after),
            Next::AtLeast(n) if count >= 0 => Next::AtLeast(n.max(after)),
            Next::Exactly(n) if count >= 0 => Next::Exactly(n.max(after)),
            // (with AUTOINCREMENT a number is not given again)
            next if count >= 0 || def.more.autoincrement => next,
            Next::AtLeast(n) | Next::Exactly(n) if after < n => t.next,
            _ => Next::Unknown,
        };
    }

    /// The next row's number, as `View::next_rowid` found it. (Nobody else changes the table
    /// while this transaction is open.)
    pub fn set_next_rowid(&mut self, table: u32, next: i64) {
        let t = self.tables.entry(table).or_default();
        if t.next != Next::Exactly(next) {
            self.undo.push(Undo::Counters { table, next: t.next, count: t.count });
            t.next = Next::Exactly(next);
        }
    }

    /// Insert `new` under `key`, or replace `old` there. Both rows are whole (every column).
    pub fn put(&mut self, def: &TableDef, key: Vec<u8>, old: Option<&[Value]>, new: &[Value], row: Vec<u8>) -> Result<()> {
        let (t, undo) = (self.tables.entry(def.id).or_default(), &mut self.undo);
        for ix in &def.indexes {
            let new_key = def.index_key(ix, new, &key)?;
            if let Some(old) = old {
                let old_key = def.index_key(ix, old, &key)?;
                if old_key == new_key {
                    continue;
                }
                if let Some(k) = old_key {
                    Self::index_change(t, undo, def.id, ix.id, k, None);
                }
            }
            if let Some(k) = new_key {
                Self::index_change(t, undo, def.id, ix.id, k, Some(Vec::new()));
            }
        }
        Self::counters(t, undo, def, old.is_none() as i64, &key);
        // (rows numbered as they come: each after every other the transaction wrote)
        match t.rows.append(key, Some(row)) {
            Ok(()) => undo.push(Undo::Last { table: def.id }),
            Err((key, row)) => {
                let prev = t.rows.insert(key.clone(), row);
                undo.push(Undo::Row { table: def.id, key, prev });
            }
        }
        Ok(())
    }

    pub fn delete(&mut self, def: &TableDef, key: Vec<u8>, old: &[Value]) -> Result<()> {
        let (t, undo) = (self.tables.entry(def.id).or_default(), &mut self.undo);
        for ix in &def.indexes {
            if let Some(k) = def.index_key(ix, old, &key)? {
                Self::index_change(t, undo, def.id, ix.id, k, None);
            }
        }
        Self::counters(t, undo, def, -1, &key);
        let prev = t.rows.insert(key.clone(), None);
        undo.push(Undo::Row { table: def.id, key, prev });
        Ok(())
    }

    pub fn create_table(&mut self, def: TableDef) {
        self.ddl.push(TableOp::CreateTable(Box::new(def.clone())));
        if Declared::is_needed(&def) {
            self.ddl.push(TableOp::Declare { table: def.id, text: Declared::of(&def).text() });
        }
        self.catalog.replace(def);
    }

    /// The table `def.id` declares what `def` does from now on, under that name: everything
    /// but the number and the types of its columns, its key and which indexes it has.
    pub fn declare(&mut self, def: TableDef) -> Result<()> {
        let text = Declared::of(&def).text();
        self.catalog.declare(def.id, &text)?;
        self.ddl.push(TableOp::Declare { table: def.id, text });
        Ok(())
    }

    /// Set (or with None remove) a view or a trigger.
    pub fn set_object(&mut self, kind: ObjectKind, name: &str, def: Option<&ObjectDef>, temp: bool) -> Result<()> {
        let text = def.map(serde_json::to_string).transpose()?;
        self.catalog.set_object(kind, name, text.as_deref(), temp)?;
        let name = name.to_string();
        self.ddl.push(if temp { TableOp::TempObject { kind, name, text } } else { TableOp::Object { kind, name, text } });
        Ok(())
    }

    /// Keep a number in the file.
    pub fn set_setting(&mut self, name: &str, value: i64) -> Result<()> {
        let text = Some(value.to_string());
        self.catalog.set_object(ObjectKind::Setting, name, text.as_deref(), false)?;
        self.ddl.push(TableOp::Object { kind: ObjectKind::Setting, name: name.to_string(), text });
        Ok(())
    }

    /// The next row of the table gets the number `next`.
    pub fn set_next(&mut self, def: &TableDef, next: i64) {
        self.ddl.push(TableOp::NextRow { table: def.id, next, at_least: false });
        let t = self.tables.entry(def.id).or_default();
        self.undo.push(Undo::Counters { table: def.id, next: t.next, count: t.count });
        t.next = Next::Exactly(next);
    }

    pub fn drop_table(&mut self, def: &TableDef) {
        self.ddl.push(TableOp::DropTable(def.id));
        self.catalog.tables.remove(&def.name);
        self.catalog.forget_retrievals_of(def.id);
        let prev = self.tables.remove(&def.id).map(Box::new);
        self.undo.push(Undo::Table { table: def.id, prev });
    }

    /// `entries` are the index entries of every row the transaction sees, built (and checked
    /// for uniqueness) by the caller.
    pub fn create_index(&mut self, def: &TableDef, index: IndexDef, entries: Vec<Vec<u8>>) {
        // (what the index declares was declared before: the entries are made by it)
        self.ddl.push(TableOp::CreateIndex { table: def.id, index: index.clone() });
        let map: Delta = entries.into_iter().map(|k| (k, Some(Vec::new()))).collect();
        let prev = self.tables.entry(def.id).or_default().indexes.insert(index.id, map);
        self.undo.push(Undo::Entries { table: def.id, index: index.id, prev });
        let mut new = def.clone();
        new.indexes.push(index);
        self.catalog.replace(new);
    }

    pub fn drop_index(&mut self, def: &TableDef, index: u32) {
        self.ddl.push(TableOp::DropIndex { table: def.id, index });
        if let Some(t) = self.tables.get_mut(&def.id) {
            let prev = t.indexes.remove(&index);
            self.undo.push(Undo::Entries { table: def.id, index, prev });
        }
        let mut new = def.clone();
        new.forget_index(index);
        self.catalog.replace(new);
    }

    pub fn add_column(&mut self, def: &TableDef, column: ColumnDef) {
        self.ddl.push(TableOp::AddColumn { table: def.id, column: Box::new(column.clone()) });
        let mut new = def.clone();
        new.columns.push(column);
        new.ready = Ready::default();
        if Declared::is_needed(&new) {
            self.ddl.push(TableOp::Declare { table: def.id, text: Declared::of(&new).text() });
        }
        self.catalog.replace(new);
    }

    pub fn create_retrieval(&mut self, def: RetrievalDef) {
        self.ddl.push(TableOp::CreateRetrieval(Box::new(def.clone())));
        self.catalog.add_retrieval(def);
    }

    pub fn drop_retrieval(&mut self, def: &RetrievalDef) {
        self.ddl.push(TableOp::DropRetrieval(def.id));
        self.catalog.forget_retrieval(def.id);
    }

    /// One of the operations on an index's generations (see `Catalog::apply_generation`).
    pub fn generation(&mut self, op: TableOp) {
        self.catalog.apply_generation(&op);
        self.ddl.push(op);
    }

    /// The row changes of one table, by key: the new row, or None for a deleted one.
    pub fn changes(&self, table: u32) -> impl Iterator<Item = (&Vec<u8>, Option<&Vec<u8>>)> {
        self.tables.get(&table).into_iter().flat_map(|t| t.rows.iter().map(|(k, v)| (k, v.as_ref())))
    }

    /// The transaction as logged operations: the schema changes in the order they were made,
    /// then every row change by table and key. And the index entries of those rows, where
    /// the transaction changed rows only and the table is no temporary one: of a schema that
    /// changed, the rows say them.
    pub fn into_parts(self) -> (Vec<TableOp>, Entries) {
        let rows_only = self.ddl.is_empty();
        let mut entries = Entries::default();
        let mut ops = self.ddl;
        let mut tables: Vec<(u32, OverlayTable)> = self.tables.into_iter().filter(|(id, _)| self.catalog.by_id(*id).is_some()).collect();
        tables.sort_by_key(|(id, _)| *id);
        ops.reserve(tables.iter().map(|(_, t)| t.rows.len() + 1).sum());
        for (table, t) in tables {
            if self.catalog.by_id(table).is_some_and(|d| d.more.autoincrement) {
                let put = t.rows.iter().rev().find(|(_, v)| v.is_some()).and_then(|(k, _)| key_int(k)).map_or(1, |k| k.saturating_add(1));
                if let Next::AtLeast(next) | Next::Exactly(next) = t.next {
                    if next > put && !t.rows.is_empty() {
                        ops.push(TableOp::NextRow { table, next, at_least: true });
                    }
                }
            }
            if rows_only && table < TEMP && !t.indexes.is_empty() {
                entries.0.push((table, t.indexes.into_iter().collect()));
            }
            for (key, row) in t.rows {
                ops.push(match row {
                    Some(row) => TableOp::Put { table, key, row },
                    None => TableOp::Delete { table, key },
                });
            }
        }
        (ops, entries)
    }
}

// ---- reading through a transaction ----

/// The tables as one reader sees them: the committed maps, with a transaction's changes on
/// top for that transaction's own statements.
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub base: &'a Tables,
    pub overlay: Option<&'a Overlay>,
}

static EMPTY: Delta = Delta::new();

impl<'a> View<'a> {
    pub fn catalog(&self) -> &'a Catalog {
        match self.overlay {
            Some(o) => &o.catalog,
            None => &self.base.catalog,
        }
    }

    /// Of the catalog: while it stays the same, so does every plan made by it.
    pub fn version(&self) -> u64 {
        match self.overlay {
            Some(o) => o.catalog.version(),
            None => self.base.catalog.version(),
        }
    }

    fn over(&self, table: u32) -> Option<&'a OverlayTable> {
        self.overlay.and_then(|o| o.tables.get(&table))
    }

    pub fn get(&self, table: u32, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.with(table, key, |row| Ok(row.full()?.into_owned()))
    }

    /// Call `f` with the row of `key`, if there is one, as a scan would give it.
    pub fn with<T>(&self, table: u32, key: &[u8], f: impl FnOnce(RowRef<'_>) -> Result<T>) -> Result<Option<T>> {
        if let Some(v) = self.over(table).and_then(|t| t.rows.get(key)) {
            return v.as_ref().map(|v| f(RowRef::of(v))).transpose();
        }
        match self.base.data.get(&table) {
            Some(d) => d.rows.with(key, f),
            None => Ok(None),
        }
    }

    /// Every row of the table in the key range, in key order, until `f` returns false.
    pub fn scan(&self, table: u32, lo: Bound<&[u8]>, hi: Bound<&[u8]>, f: &mut Emit<'_>) -> Result<()> {
        self.scan_dir(table, lo, hi, false, f)
    }

    /// `scan`, from the last key of the range down when `rev`.
    pub fn scan_dir(&self, table: u32, lo: Bound<&[u8]>, hi: Bound<&[u8]>, rev: bool, f: &mut Emit<'_>) -> Result<()> {
        if !range_ok(lo, hi) {
            return Ok(());
        }
        let over = self.over(table).map_or(&EMPTY, |t| &t.rows).range((lo, hi));
        let base = |g: &mut Emit<'_>| match self.base.data.get(&table) {
            Some(d) => d.rows.scan_dir(lo, hi, rev, g),
            None => Ok(()),
        };
        if rev {
            merge_scan(base, over.rev(), None, true, f)
        } else {
            merge_scan(base, over, None, false, f)
        }
    }

    /// Every entry of the index in the key range (indexed values, then the primary key).
    pub fn index_scan(&self, table: u32, index: u32, lo: Bound<&[u8]>, hi: Bound<&[u8]>, f: &mut dyn FnMut(&[u8]) -> Result<bool>) -> Result<()> {
        self.index_scan_dir(table, index, lo, hi, false, f)
    }

    /// `index_scan`, from the last entry of the range down when `rev`.
    pub fn index_scan_dir(&self, table: u32, index: u32, lo: Bound<&[u8]>, hi: Bound<&[u8]>, rev: bool, f: &mut dyn FnMut(&[u8]) -> Result<bool>) -> Result<()> {
        if !range_ok(lo, hi) {
            return Ok(());
        }
        let over = self.over(table).and_then(|t| t.indexes.get(&index)).unwrap_or(&EMPTY).range((lo, hi));
        let base = |g: &mut Emit<'_>| match self.base.data.get(&table).and_then(|d| d.indexes.get(&index)) {
            Some(m) => m.scan_dir(lo, hi, rev, g),
            None => Ok(()),
        };
        let mut each = |k: &[u8], _: RowRef<'_>| f(k);
        if rev {
            merge_scan(base, over.rev(), None, true, &mut each)
        } else {
            merge_scan(base, over, None, false, &mut each)
        }
    }

    /// About how many bytes the rows of the table take (an index of it: its entries), without
    /// what of long rows lies apart.
    pub fn bytes(&self, table: u32, index: Option<u32>) -> u64 {
        let map = self.base.data.get(&table).and_then(|d| match index {
            None => Some(&d.rows),
            Some(ix) => d.indexes.get(&ix),
        });
        map.map_or(0, |m| m.leaves.len() as u64 * PAGE as u64 + m.delta_bytes as u64)
    }

    /// Rows in the table (exact: the committed count plus the transaction's own changes).
    pub fn rows(&self, table: u32) -> u64 {
        (self.base.rows(table) as i64 + self.over(table).map_or(0, |t| t.count)).max(0) as u64
    }

    /// Whether row number `id` is above every row of the table, as far as that is known
    /// without reading it: rows that come in the order of their numbers are not looked for
    /// before they are written. (Not for AUTOINCREMENT, whose count `sqlite_sequence` may
    /// be set below its rows.)
    pub fn above_all(&self, def: &TableDef, id: i64) -> bool {
        let known = self.known_next(def.id);
        let above = !def.more.autoincrement && known != 0 && id >= known;
        debug_assert!(!above || !self.with(def.id, &rowid_key(id), |_| Ok(())).is_ok_and(|r| r.is_some()), "row {id} of {} is there, and its next row was to be {known}", def.name);
        above
    }

    /// The number the next row gets, where no row has to be read to know it (else 0).
    fn known_next(&self, table: u32) -> i64 {
        let base = self.base.data.get(&table).map_or(0, |d| d.next_rowid);
        match self.over(table).map_or(Next::Base, |t| t.next) {
            Next::Exactly(n) => n,
            Next::Base => base,
            Next::AtLeast(n) if base != 0 => n.max(base),
            _ => 0,
        }
    }

    /// The key a new row gets when it does not bring one: one more than the highest there is
    /// (with AUTOINCREMENT, than the highest there ever was).
    pub fn next_rowid(&self, table: u32) -> Result<i64> {
        let known = self.known_next(table);
        if known != 0 {
            return Ok(known);
        }
        let next = self.top(table)?.map_or(1, |t| t.saturating_add(1));
        let never_again = self.catalog().by_id(table).is_some_and(|t| t.more.autoincrement);
        Ok(if never_again { next.max(1) } else { next })
    }

    /// The highest row number in the table.
    pub fn top(&self, table: u32) -> Result<Option<i64>> {
        let mut top = None;
        self.scan_dir(table, Bound::Unbounded, Bound::Unbounded, true, &mut |k, _| {
            top = key_int(k);
            Ok(false)
        })?;
        Ok(top)
    }

    /// The number the next row of the table gets is counted on from the highest there ever
    /// was: what `sqlite_sequence` says, for a table that was written to.
    pub fn sequence(&self, table: u32) -> Result<i64> {
        Ok(self.next_rowid(table)? - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;

    fn rand(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// The range read forwards; read backwards it must be the same entries in reverse.
    fn all(m: &DiskMap, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let read = |rev: bool| {
            let mut out = Vec::new();
            m.scan_dir(lo, hi, rev, &mut |k, r| {
                out.push((k.to_vec(), r.full()?.into_owned()));
                Ok(true)
            })
            .unwrap();
            out
        };
        let out = read(false);
        let mut back = read(true);
        back.reverse();
        assert_eq!(back, out, "read backwards");
        // a scan that is told to stop gets nothing more
        for rev in [false, true] {
            let mut seen = 0;
            m.scan_dir(lo, hi, rev, &mut |k, _| {
                seen += 1;
                assert_eq!(k, if rev { &out[out.len() - seen].0[..] } else { &out[seen - 1].0[..] });
                Ok(seen < 3)
            })
            .unwrap();
            assert_eq!(seen, out.len().min(3));
        }
        out
    }

    /// Also with long rows as the versions before E14 wrote them (the whole row in its blob)
    /// for the first rounds, and as now from then on: the leaves then hold both kinds.
    #[test]
    fn map_matches_a_model_through_checkpoints_splits_merges_and_reopen() {
        for (keep, old_first) in [(true, false), (false, false), (true, true), (false, true)] {
            let io: Arc<SimIo> = Arc::new(SimIo::new());
            let store = Arc::new(Store::create(io.clone(), 64).unwrap());
            let mut m = DiskMap::new(store.clone(), keep);
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            let mut x = 7u64;
            let mut seq = 0u64;
            let mut most_leaves = 0;
            for round in 0..14 {
                m.whole = old_first && round < 5;
                // grow for eight rounds, then delete most of it
                if round >= 8 {
                    let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
                    for key in keys {
                        if rand(&mut x) % 10 < 6 {
                            m.delete(key.clone());
                            model.remove(&key);
                        }
                    }
                }
                for _ in 0..(if round >= 8 { 30 } else { 3000 }) {
                    let key = format!("k{:06}", rand(&mut x) % 20_000).into_bytes();
                    if rand(&mut x) % 8 == 0 {
                        m.delete(key.clone());
                        model.remove(&key);
                    } else {
                        // mostly short rows, some long enough for a blob
                        let len = if rand(&mut x) % 40 == 0 { 2000 + rand(&mut x) % 9000 } else { rand(&mut x) % 120 };
                        let value: Vec<u8> = (0..len).map(|i| (i as u8) ^ (rand(&mut x) as u8)).collect();
                        m.put(key.clone(), value.clone());
                        model.insert(key, value);
                    }
                }
                // reads see the delta before the checkpoint
                let expect: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                assert_eq!(all(&m, Bound::Unbounded, Bound::Unbounded), expect, "round {round} before the checkpoint");
                // single keys too: every one that was changed or deleted since the last
                // checkpoint, and others
                let mut y = x;
                let probes: Vec<Vec<u8>> = m.delta.keys().cloned().chain((0..200).map(|_| format!("k{:06}", rand(&mut y) % 20_000).into_bytes())).collect();
                for key in &probes {
                    assert_eq!(m.get(key).unwrap(), model.get(key).cloned(), "round {round} before the checkpoint");
                    // in place, a long row shows its head until the rest is asked for
                    let head = m.with(key, |r| Ok(r.head().to_vec())).unwrap();
                    assert_eq!(head.is_some(), model.contains_key(key), "round {round} before the checkpoint");
                    assert!(head.is_none_or(|h| model[key].starts_with(&h)));
                }
                let mut cp = store.checkpoint();
                m.flush(&mut cp).unwrap();
                seq += 1;
                let rel = cp.finish(&postcard::to_allocvec(&m.meta()).unwrap(), seq).unwrap();
                store.release(rel);
                assert_eq!(m.delta_bytes(), 0);
                assert_eq!(all(&m, Bound::Unbounded, Bound::Unbounded), expect, "round {round}");
                most_leaves = most_leaves.max(m.leaf_count());
                // what the leaves hold of each kind, and what the blobs take: a row's head is
                // in its leaf only
                let (mut whole, mut rest, mut blob_bytes, mut long_bytes) = (0, 0, 0usize, 0usize);
                for leaf in &m.leaves {
                    let page = m.pages.page(leaf.page as usize).unwrap();
                    for i in 0..count(&page) {
                        let e = entry(&page, i);
                        if let Some(b) = e.blob {
                            let row = &model[e.key];
                            assert_eq!(b.len as usize, if e.rest { row.len() - HEAD } else { row.len() });
                            if e.rest {
                                rest += 1;
                            } else {
                                whole += 1;
                            }
                            blob_bytes += b.len as usize;
                            long_bytes += row.len();
                        }
                    }
                }
                assert_eq!(blob_bytes, long_bytes - rest * HEAD, "round {round}");
                if round == 7 {
                    assert!(rest > 100 && (whole > 50) == old_first && (whole == 0) != old_first, "{whole} rows whole in their blob, of {rest} the rest");
                }
                for _ in 0..200 {
                    let key = format!("k{:06}", rand(&mut x) % 20_000).into_bytes();
                    assert_eq!(m.get(&key).unwrap(), model.get(&key).cloned());
                    let head = m.with(&key, |r| Ok(r.head().to_vec())).unwrap();
                    assert_eq!(head.is_some(), model.contains_key(&key));
                    assert!(head.is_none_or(|h| model[&key].starts_with(&h)));
                    let hi = format!("k{:06}", rand(&mut x) % 20_000).into_bytes();
                    let (a, b) = if rand(&mut x) % 2 == 0 { (Bound::Included(&key[..]), Bound::Excluded(&hi[..])) } else { (Bound::Excluded(&key[..]), Bound::Included(&hi[..])) };
                    let got = all(&m, a, b);
                    let want: Vec<(Vec<u8>, Vec<u8>)> = if range_ok(a, b) { model.range::<[u8], _>((a, b)).map(|(k, v)| (k.clone(), v.clone())).collect() } else { Vec::new() };
                    assert_eq!(got, want);
                }
            }
            assert!(most_leaves > 20, "{most_leaves} leaves at most");
            assert!(m.leaf_count() < most_leaves / 8, "{} leaves left of {most_leaves} for {} entries", m.leaf_count(), model.len());
            // the rows that lie whole in their blobs written as now, with changes that no
            // checkpoint has written yet beside them: the same rows, none of them whole
            let whole = |m: &DiskMap| {
                let mut n = 0;
                for leaf in &m.leaves {
                    let page = m.pages.page(leaf.page as usize).unwrap();
                    n += (0..count(&page)).filter(|&i| entry(&page, i).blob.is_some_and(|_| !entry(&page, i).rest)).count();
                }
                n as u64
            };
            let before = whole(&m);
            assert_eq!(before > 0, old_first, "{before} rows whole in their blobs");
            for i in 0..40u64 {
                let key = format!("k{:06}", i * 499).into_bytes();
                let value: Vec<u8> = (0..(i % 4) * 1500).map(|j| (j as u8) ^ (i as u8)).collect();
                m.put(key.clone(), value.clone());
                model.insert(key, value);
            }
            let mut cp = store.checkpoint();
            assert_eq!(m.rest_only(&mut cp).unwrap(), before);
            m.flush(&mut cp).unwrap();
            let rel = cp.finish(&postcard::to_allocvec(&m.meta()).unwrap(), seq + 1).unwrap();
            store.release(rel);
            assert_eq!(whole(&m), 0);
            let expect: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(all(&m, Bound::Unbounded, Bound::Unbounded), expect, "after the rows whole in their blobs were written as now");
            let store2 = Arc::new(Store::open(io, 64).unwrap());
            let meta: MapMeta = postcard::from_bytes(&store2.read_blob(store2.snapshot()).unwrap()).unwrap();
            let m2 = DiskMap::restore(store2, &meta, keep);
            let expect: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(all(&m2, Bound::Unbounded, Bound::Unbounded), expect);
        }
    }

    /// A table loaded in one go, or an index made over one: the leaves of the first
    /// checkpoint are full. Entries that come between them later split a leaf as before.
    #[test]
    fn the_first_leaves_of_a_map_are_full() {
        let io: Arc<SimIo> = Arc::new(SimIo::new());
        let store = Arc::new(Store::create(io, 64).unwrap());
        let mut m = DiskMap::new(store.clone(), true);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let row = |i: u32| (format!("k{:06}", i * 2).into_bytes(), vec![i as u8; 90]);
        for i in 0..20_000 {
            let (k, v) = row(i);
            m.put(k.clone(), v.clone());
            model.insert(k, v);
        }
        let checkpoint = |m: &mut DiskMap, seq: u64| {
            let mut cp = store.checkpoint();
            m.flush(&mut cp).unwrap();
            let rel = cp.finish(&postcard::to_allocvec(&m.meta()).unwrap(), seq).unwrap();
            store.release(rel);
        };
        checkpoint(&mut m, 1);
        // an entry: its offset, the five bytes before the key, the key and the row
        let bytes: usize = 20_000 * (2 + 5 + 7 + 90);
        let full = bytes.div_ceil(PAGE - 64 - 104);
        assert!(m.leaf_count() <= full, "{} leaves for {bytes} bytes; {full} when they are full", m.leaf_count());
        assert_eq!(all(&m, Bound::Unbounded, Bound::Unbounded).len(), 20_000);
        // rows between the others: every leaf they reach is split, and nothing is lost
        for i in (0..20_000).step_by(40) {
            let key = format!("k{:06}", i * 2 + 1).into_bytes();
            m.put(key.clone(), vec![7; 90]);
            model.insert(key, vec![7; 90]);
        }
        checkpoint(&mut m, 2);
        let expect: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(all(&m, Bound::Unbounded, Bound::Unbounded), expect);
        assert!(m.leaf_count() > full && m.leaf_count() <= full * 2 + 1, "{} leaves after the splits", m.leaf_count());
    }
}

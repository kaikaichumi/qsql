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
//! all of them the new way: `DiskMap::rest_only`.)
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
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paged::{PagedArray, PagedMeta};
use crate::store::{BlobRef, Checkpoint, Store, PAGE};
use crate::value::{decode_one, decode_row, decode_row_into, encode_key, encode_keys, key_int, Type, Value};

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
pub enum RowRef<'a> {
    Full(&'a [u8]),
    Split { head: &'a [u8], blob: BlobRef, rest: bool, store: &'a Store },
}

impl<'a> RowRef<'a> {
    pub fn head(&self) -> &'a [u8] {
        match self {
            RowRef::Full(b) => b,
            RowRef::Split { head, .. } => head,
        }
    }

    pub fn full(&self) -> Result<Cow<'a, [u8]>> {
        match self {
            RowRef::Full(b) => Ok(Cow::Borrowed(b)),
            RowRef::Split { blob, store, rest: false, .. } => Ok(Cow::Owned(store.read_blob(*blob)?)),
            RowRef::Split { head, blob, store, rest: true } => {
                let mut row = Vec::with_capacity(head.len() + blob.len as usize);
                row.extend_from_slice(head);
                row.extend_from_slice(&store.read_blob(*blob)?);
                Ok(Cow::Owned(row))
            }
        }
    }
}

pub type Emit<'f> = dyn FnMut(&[u8], RowRef<'_>) -> Result<bool> + 'f;
type Delta = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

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
        match self.blob {
            Some(blob) => RowRef::Split { head: self.head, blob, rest: self.rest, store },
            None => RowRef::Full(self.head),
        }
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
fn merge_scan<'o>(base: impl FnOnce(&mut Emit<'_>) -> Result<()>, over: impl Iterator<Item = (&'o Vec<u8>, &'o Option<Vec<u8>>)>, rev: bool, f: &mut Emit<'_>) -> Result<()> {
    let mut over = over.peekable();
    let mut stopped = false;
    base(&mut |k, r| {
        while let Some((ok, ov)) = over.peek() {
            // where the change lies from the base entry, in the direction walked
            let side = if rev { k.cmp(ok.as_slice()) } else { ok.as_slice().cmp(k) };
            match side {
                Ordering::Less => {
                    if let Some(v) = ov {
                        if !f(ok, RowRef::Full(v))? {
                            stopped = true;
                            return Ok(false);
                        }
                    }
                    over.next();
                }
                Ordering::Equal => {
                    let go = match ov {
                        Some(v) => f(ok, RowRef::Full(v))?,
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
                if !f(ok, RowRef::Full(v))? {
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
}

impl DiskMap {
    pub fn new(store: Arc<Store>, keep: bool) -> Self {
        DiskMap { pages: PagedArray::new(store.clone(), PAGE, keep), store, leaves: Vec::new(), free: Vec::new(), delta: BTreeMap::new(), delta_bytes: 0, whole: false }
    }

    pub fn restore(store: Arc<Store>, meta: &MapMeta, keep: bool) -> Self {
        DiskMap {
            pages: PagedArray::restore(store.clone(), &meta.pages, keep),
            store,
            leaves: meta.leaves.iter().map(|(first, page, count)| Leaf { first: first.clone(), page: *page, count: *count }).collect(),
            free: meta.free.clone(),
            delta: BTreeMap::new(),
            delta_bytes: 0,
            whole: false,
        }
    }

    /// Only after `flush`.
    pub fn meta(&self) -> MapMeta {
        debug_assert!(self.delta.is_empty(), "meta is taken after flush");
        MapMeta { pages: self.pages.meta(), leaves: self.leaves.iter().map(|l| (l.first.clone(), l.page, l.count)).collect(), free: self.free.clone() }
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.pages.set_keep(keep);
    }

    pub fn resident_bytes(&self) -> usize {
        self.pages.resident_bytes() + self.leaves.iter().map(|l| l.first.len() + 40).sum::<usize>() + self.delta_bytes
    }

    /// Bytes only a checkpoint can drop.
    pub fn delta_bytes(&self) -> usize {
        self.delta_bytes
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
            return v.as_ref().map(|v| f(RowRef::Full(v))).transpose();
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
                return f(e.row(&self.store)).map(Some);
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

    pub fn delete(&mut self, key: Vec<u8>) {
        self.change(key, None);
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
                if !f(e.key, e.row(&self.store))? {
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
                if !f(e.key, e.row(&self.store))? {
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
        let over = self.delta.range::<[u8], _>((lo, hi));
        if rev {
            merge_scan(|g| self.scan_leaves_rev(lo, hi, g), over.rev(), true, f)
        } else {
            merge_scan(|g| self.scan_leaves(lo, hi, g), over, false, f)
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
}

impl ColumnDef {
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
}

impl TableDef {
    pub fn col(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Whether new rows may take their key from the table's counter: a hidden row number, or
    /// a primary key that is one INTEGER column.
    pub fn int_key(&self) -> bool {
        self.pk.is_empty() || (self.pk.len() == 1 && self.columns[self.pk[0] as usize].ty == Type::Int)
    }

    pub fn key_of(&self, row: &[Value]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.pk.len() * 10);
        for &c in &self.pk {
            encode_key(&row[c as usize], &mut out)?;
        }
        check_key(&out, "primary key")?;
        Ok(out)
    }

    pub fn index_key(&self, ix: &IndexDef, row: &[Value], pk: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(ix.columns.len() * 10 + pk.len());
        for &c in &ix.columns {
            encode_key(row.get(c as usize).unwrap_or(&Value::Null), &mut out)?;
        }
        out.extend_from_slice(pk);
        check_key(&out, &ix.name)?;
        Ok(out)
    }

    /// Columns an index entry is computed from: one past the highest indexed column.
    fn index_width(&self) -> usize {
        self.indexes.iter().flat_map(|ix| ix.columns.iter()).map(|&c| c as usize + 1).max().unwrap_or(0)
    }

    /// The first `want` columns of a stored row; columns added after the row was written get
    /// their default.
    pub fn decode(&self, bytes: &[u8], want: usize) -> Result<Vec<Value>> {
        let want = want.min(self.columns.len());
        let mut row = decode_row(bytes, want).ok_or_else(|| Error::Corrupt(format!("table {}", self.name), "a row does not decode".into()))?;
        for c in row.len()..want {
            row.push(self.columns[c].default_value());
        }
        Ok(row)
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
        if let RowRef::Split { head, .. } = row {
            if decode_row_into(head, used, out).is_some() {
                pad(out);
                return Ok(());
            }
        }
        let full = row.full()?;
        decode_row_into(&full, used, out).ok_or_else(|| Error::Corrupt(format!("table {}", self.name), "a row does not decode".into()))?;
        pad(out);
        Ok(())
    }

    /// The same from a scan's row: the head alone when it holds the wanted columns.
    pub fn decode_ref(&self, row: &RowRef<'_>, want: usize) -> Result<Vec<Value>> {
        let want = want.min(self.columns.len());
        if let RowRef::Split { head, .. } = row {
            if let Some(mut out) = decode_row(head, want) {
                for c in out.len()..want {
                    out.push(self.columns[c].default_value());
                }
                return Ok(out);
            }
        }
        self.decode(&row.full()?, want)
    }
}

fn check_key(key: &[u8], what: &str) -> Result<()> {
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

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Arc<TableDef>>,
    /// Every retrieval definition, by its own name: the index's name for its first
    /// generation, `index#number` for the later ones.
    pub retrievals: BTreeMap<String, Arc<RetrievalDef>>,
    /// By index name.
    pub generations: BTreeMap<String, Generations>,
    pub next_id: u32,
}

impl Catalog {
    pub fn get(&self, name: &str) -> Option<&Arc<TableDef>> {
        self.tables.get(name)
    }

    pub fn by_id(&self, id: u32) -> Option<&Arc<TableDef>> {
        self.tables.values().find(|t| t.id == id)
    }

    /// The table that owns an index name (index names are unique in the database).
    pub fn index_owner(&self, name: &str) -> Option<(&Arc<TableDef>, &IndexDef)> {
        self.tables.values().find_map(|t| t.indexes.iter().find(|ix| ix.name == name).map(|ix| (t, ix)))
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
                self.add_retrieval(def.clone());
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
}

/// One logged change to the tables.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TableOp {
    CreateTable(TableDef),
    DropTable(u32),
    CreateIndex { table: u32, index: IndexDef },
    DropIndex { table: u32, index: u32 },
    AddColumn { table: u32, column: ColumnDef },
    /// Insert the row or replace the one with this key.
    Put { table: u32, key: Vec<u8>, row: Vec<u8> },
    Delete { table: u32, key: Vec<u8> },
    /// A retrieval index over a table (E8); the state creates its space.
    CreateRetrieval(RetrievalDef),
    /// By id; the state drops its space.
    DropRetrieval(u32),
    /// A new generation of the retrieval index `index` (E11): an empty space that receives
    /// every write from now on and is filled from the table in the background.
    CreateGeneration { index: String, number: u32, def: RetrievalDef },
    /// The rows of the table up to `after` are in the generation `id`; `done`: all of them.
    Filled { id: u32, after: Option<Vec<u8>>, rows: u64, done: bool },
    /// The generation `id` answers the queries of `index` from this commit on.
    SwitchGeneration { index: String, id: u32 },
    /// The generation `id` of `index` is dropped with its space.
    DropGeneration { index: String, id: u32 },
}

// ---- the committed tables ----

struct TableData {
    rows: DiskMap,
    indexes: HashMap<u32, DiskMap>,
    count: u64,
    next_rowid: i64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct TablesMeta {
    next_id: u32,
    tables: Vec<TableMeta>,
}

#[derive(Serialize, Deserialize)]
struct TableMeta {
    def: TableDef,
    rows: MapMeta,
    indexes: Vec<(u32, MapMeta)>,
    count: u64,
    next_rowid: i64,
}

pub struct Tables {
    pub catalog: Catalog,
    data: HashMap<u32, TableData>,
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
        Tables { catalog: Catalog::default(), data: HashMap::new(), dropped: Vec::new(), store, keep, whole_rows: false }
    }

    pub fn restore(store: Arc<Store>, meta: TablesMeta, keep: bool) -> Self {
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
        t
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
        for def in self.catalog.tables.values() {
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
        self.maps().map(DiskMap::delta_bytes).sum()
    }

    pub fn rows(&self, table: u32) -> u64 {
        self.data.get(&table).map_or(0, |d| d.count)
    }

    fn data_mut(&mut self, table: u32) -> Result<(Arc<TableDef>, &mut TableData)> {
        let def = self.catalog.by_id(table).cloned().ok_or_else(|| corrupt(format!("no table {table}")))?;
        let data = self.data.get_mut(&table).ok_or_else(|| corrupt(format!("table {} has no data", def.name)))?;
        Ok((def, data))
    }

    /// Apply one committed change: the same derivation at commit, on replay and on a replica.
    pub fn apply(&mut self, op: &TableOp) -> Result<()> {
        match op {
            TableOp::CreateTable(def) => {
                let mut data = TableData { rows: DiskMap::new(self.store.clone(), self.keep), indexes: HashMap::new(), count: 0, next_rowid: 1 };
                for ix in &def.indexes {
                    data.indexes.insert(ix.id, DiskMap::new(self.store.clone(), self.keep));
                }
                let top = def.indexes.iter().map(|ix| ix.id).max().unwrap_or(0).max(def.id) + 1;
                self.catalog.next_id = self.catalog.next_id.max(top);
                self.data.insert(def.id, data);
                self.catalog.replace(def.clone());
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
                let want = index.columns.iter().map(|&c| c as usize + 1).max().unwrap_or(0);
                let mut keys = Vec::new();
                data.rows.scan(Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
                    keys.push(def.index_key(index, &def.decode_ref(&r, want)?, k)?);
                    Ok(true)
                })?;
                for k in keys {
                    map.put(k, Vec::new());
                }
                data.indexes.insert(index.id, map);
                let mut new = (*def).clone();
                new.indexes.push(index.clone());
                self.catalog.next_id = self.catalog.next_id.max(index.id + 1);
                self.catalog.replace(new);
            }
            TableOp::DropIndex { table, index } => {
                let (def, data) = self.data_mut(*table)?;
                let gone = data.indexes.remove(index);
                let mut new = (*def).clone();
                new.indexes.retain(|ix| ix.id != *index);
                self.dropped.extend(gone);
                self.catalog.replace(new);
            }
            TableOp::AddColumn { table, column } => {
                let (def, _) = self.data_mut(*table)?;
                let mut new = (*def).clone();
                new.columns.push(column.clone());
                self.catalog.replace(new);
            }
            TableOp::Put { table, key, row } => {
                let (def, data) = self.data_mut(*table)?;
                let old = data.rows.get(key)?;
                if !def.indexes.is_empty() {
                    let want = def.index_width();
                    let new = def.decode(row, want)?;
                    let old = old.as_deref().map(|o| def.decode(o, want)).transpose()?;
                    for ix in &def.indexes {
                        let map = data.indexes.get_mut(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))?;
                        let new_key = def.index_key(ix, &new, key)?;
                        if let Some(old) = &old {
                            let old_key = def.index_key(ix, old, key)?;
                            if old_key == new_key {
                                continue;
                            }
                            map.delete(old_key);
                        }
                        map.put(new_key, Vec::new());
                    }
                }
                if old.is_none() {
                    data.count += 1;
                }
                if def.int_key() {
                    if let Some(k) = key_int(key) {
                        data.next_rowid = data.next_rowid.max(k.saturating_add(1));
                    }
                }
                data.rows.put(key.clone(), row.clone());
            }
            TableOp::Delete { table, key } => {
                let (def, data) = self.data_mut(*table)?;
                let Some(old) = data.rows.get(key)? else { return Ok(()) };
                if !def.indexes.is_empty() {
                    let old = def.decode(&old, def.index_width())?;
                    for ix in &def.indexes {
                        let map = data.indexes.get_mut(&ix.id).ok_or_else(|| corrupt(format!("index {} has no data", ix.name)))?;
                        map.delete(def.index_key(ix, &old, key)?);
                    }
                }
                data.count -= 1;
                data.rows.delete(key.clone());
            }
            TableOp::CreateRetrieval(def) => self.catalog.add_retrieval(def.clone()),
            TableOp::DropRetrieval(id) => self.catalog.forget_retrieval(*id),
            TableOp::CreateGeneration { .. } | TableOp::Filled { .. } | TableOp::SwitchGeneration { .. } | TableOp::DropGeneration { .. } => self.catalog.apply_generation(op),
        }
        Ok(())
    }
}

// ---- a transaction's uncommitted changes ----

#[derive(Default)]
struct OverlayTable {
    rows: Delta,
    /// Per index: entries added (Some) or hidden (None) relative to the committed index.
    indexes: HashMap<u32, Delta>,
    next_rowid: Option<i64>,
    count: i64,
}

enum Undo {
    Row { table: u32, key: Vec<u8>, prev: Option<Option<Vec<u8>>> },
    Index { table: u32, index: u32, key: Vec<u8>, prev: Option<Option<Vec<u8>>> },
    Counters { table: u32, next_rowid: Option<i64>, count: i64 },
}

pub struct Overlay {
    /// The catalog as this transaction sees it.
    pub catalog: Catalog,
    ddl: Vec<TableOp>,
    tables: HashMap<u32, OverlayTable>,
    /// How to take back the row changes of the statement in progress.
    undo: Vec<Undo>,
}

impl Overlay {
    pub fn new(catalog: Catalog) -> Self {
        Overlay { catalog, ddl: Vec::new(), tables: HashMap::new(), undo: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.ddl.is_empty() && self.tables.values().all(|t| t.rows.is_empty())
    }

    /// Start of a statement: its row changes can be taken back with `rollback_statement`.
    pub fn begin_statement(&mut self) {
        self.undo.clear();
    }

    pub fn rollback_statement(&mut self) {
        while let Some(u) = self.undo.pop() {
            match u {
                Undo::Row { table, key, prev } => {
                    if let Some(t) = self.tables.get_mut(&table) {
                        match prev {
                            Some(v) => t.rows.insert(key, v),
                            None => t.rows.remove(&key),
                        };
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
                Undo::Counters { table, next_rowid, count } => {
                    if let Some(t) = self.tables.get_mut(&table) {
                        t.next_rowid = next_rowid;
                        t.count = count;
                    }
                }
            }
        }
    }

    fn index_change(&mut self, table: u32, index: u32, key: Vec<u8>, value: Option<Vec<u8>>) {
        let prev = self.tables.entry(table).or_default().indexes.entry(index).or_default().insert(key.clone(), value);
        self.undo.push(Undo::Index { table, index, key, prev });
    }

    fn counters(&mut self, table: u32, count: i64, next: Option<i64>) {
        let t = self.tables.entry(table).or_default();
        self.undo.push(Undo::Counters { table, next_rowid: t.next_rowid, count: t.count });
        t.count += count;
        if let Some(n) = next {
            t.next_rowid = Some(t.next_rowid.map_or(n, |m| m.max(n)));
        }
    }

    /// Insert `new` under `key`, or replace `old` there. Both rows are whole (every column).
    pub fn put(&mut self, def: &TableDef, key: Vec<u8>, old: Option<&[Value]>, new: &[Value], row: Vec<u8>) -> Result<()> {
        for ix in &def.indexes {
            let new_key = def.index_key(ix, new, &key)?;
            if let Some(old) = old {
                let old_key = def.index_key(ix, old, &key)?;
                if old_key == new_key {
                    continue;
                }
                self.index_change(def.id, ix.id, old_key, None);
            }
            self.index_change(def.id, ix.id, new_key, Some(Vec::new()));
        }
        let next = if def.int_key() { key_int(&key).map(|k| k.saturating_add(1)) } else { None };
        self.counters(def.id, old.is_none() as i64, next);
        let prev = self.tables.entry(def.id).or_default().rows.insert(key.clone(), Some(row));
        self.undo.push(Undo::Row { table: def.id, key, prev });
        Ok(())
    }

    pub fn delete(&mut self, def: &TableDef, key: Vec<u8>, old: &[Value]) -> Result<()> {
        for ix in &def.indexes {
            self.index_change(def.id, ix.id, def.index_key(ix, old, &key)?, None);
        }
        self.counters(def.id, -1, None);
        let prev = self.tables.entry(def.id).or_default().rows.insert(key.clone(), None);
        self.undo.push(Undo::Row { table: def.id, key, prev });
        Ok(())
    }

    pub fn create_table(&mut self, def: TableDef) {
        self.ddl.push(TableOp::CreateTable(def.clone()));
        self.catalog.replace(def);
    }

    pub fn drop_table(&mut self, def: &TableDef) {
        self.ddl.push(TableOp::DropTable(def.id));
        self.catalog.tables.remove(&def.name);
        self.catalog.forget_retrievals_of(def.id);
        self.tables.remove(&def.id);
    }

    /// `entries` are the index entries of every row the transaction sees, built (and checked
    /// for uniqueness) by the caller.
    pub fn create_index(&mut self, def: &TableDef, index: IndexDef, entries: Vec<Vec<u8>>) {
        self.ddl.push(TableOp::CreateIndex { table: def.id, index: index.clone() });
        let map = self.tables.entry(def.id).or_default().indexes.entry(index.id).or_default();
        for k in entries {
            map.insert(k, Some(Vec::new()));
        }
        let mut new = def.clone();
        new.indexes.push(index);
        self.catalog.replace(new);
    }

    pub fn drop_index(&mut self, def: &TableDef, index: u32) {
        self.ddl.push(TableOp::DropIndex { table: def.id, index });
        if let Some(t) = self.tables.get_mut(&def.id) {
            t.indexes.remove(&index);
        }
        let mut new = def.clone();
        new.indexes.retain(|ix| ix.id != index);
        self.catalog.replace(new);
    }

    pub fn add_column(&mut self, def: &TableDef, column: ColumnDef) {
        self.ddl.push(TableOp::AddColumn { table: def.id, column: column.clone() });
        let mut new = def.clone();
        new.columns.push(column);
        self.catalog.replace(new);
    }

    pub fn create_retrieval(&mut self, def: RetrievalDef) {
        self.ddl.push(TableOp::CreateRetrieval(def.clone()));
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
    /// then every row change by table and key.
    pub fn into_ops(self) -> Vec<TableOp> {
        let mut ops = self.ddl;
        let mut tables: Vec<(u32, OverlayTable)> = self.tables.into_iter().filter(|(id, _)| self.catalog.by_id(*id).is_some()).collect();
        tables.sort_by_key(|(id, _)| *id);
        for (table, t) in tables {
            for (key, row) in t.rows {
                ops.push(match row {
                    Some(row) => TableOp::Put { table, key, row },
                    None => TableOp::Delete { table, key },
                });
            }
        }
        ops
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

static EMPTY: Delta = BTreeMap::new();

impl<'a> View<'a> {
    pub fn catalog(&self) -> &'a Catalog {
        match self.overlay {
            Some(o) => &o.catalog,
            None => &self.base.catalog,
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
            return v.as_ref().map(|v| f(RowRef::Full(v))).transpose();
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
        let over = self.over(table).map_or(&EMPTY, |t| &t.rows).range::<[u8], _>((lo, hi));
        let base = |g: &mut Emit<'_>| match self.base.data.get(&table) {
            Some(d) => d.rows.scan_dir(lo, hi, rev, g),
            None => Ok(()),
        };
        if rev {
            merge_scan(base, over.rev(), true, f)
        } else {
            merge_scan(base, over, false, f)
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
        let over = self.over(table).and_then(|t| t.indexes.get(&index)).unwrap_or(&EMPTY).range::<[u8], _>((lo, hi));
        let base = |g: &mut Emit<'_>| match self.base.data.get(&table).and_then(|d| d.indexes.get(&index)) {
            Some(m) => m.scan_dir(lo, hi, rev, g),
            None => Ok(()),
        };
        let mut each = |k: &[u8], _: RowRef<'_>| f(k);
        if rev {
            merge_scan(base, over.rev(), true, &mut each)
        } else {
            merge_scan(base, over, false, &mut each)
        }
    }

    /// Rows in the table (exact: the committed count plus the transaction's own changes).
    pub fn rows(&self, table: u32) -> u64 {
        (self.base.rows(table) as i64 + self.over(table).map_or(0, |t| t.count)).max(0) as u64
    }

    /// The key a new row gets when it does not bring one.
    pub fn next_rowid(&self, table: u32) -> i64 {
        let base = self.base.data.get(&table).map_or(1, |d| d.next_rowid);
        self.over(table).and_then(|t| t.next_rowid).map_or(base, |n| n.max(base))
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

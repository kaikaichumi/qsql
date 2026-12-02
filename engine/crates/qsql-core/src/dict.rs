//! A dictionary from byte strings to dense ids whose entries live in sorted leaf pages of the
//! store (E5.5): the term vocabulary and the document names. Only the leaves' first keys are
//! resident (a few dozen bytes per 16 KiB leaf), plus the keys added since the last
//! checkpoint. A lookup is a binary search over the first keys, one page read (through the
//! pool under a budget, cached without one) and a binary search inside the leaf. A checkpoint
//! rewrites only the leaves that received new keys, splitting a leaf that outgrows its page.
//! Ids are assigned in insertion order and never change; keys are never removed.
//!
//! The keys seen (new, or looked up for a write) are kept in a hash table, so the hundreds of
//! term lookups of each chunk written cost one probe each: a key of up to seven bytes (a CJK
//! character or pair, a short word) is packed into the table's own slot. Ids never change, so
//! the table stays right across checkpoints; it is kept while it is small (and, without a
//! memory budget, whatever its size), so a write right after a checkpoint does not go back
//! to the leaves for every term.
//!
//! Leaf page layout: entry count (u16), one u16 offset per entry, then the entries in key
//! order, each as key length (u16), id (u32) and the key bytes.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hash::FastMap;
use crate::paged::{PagedArray, PagedMeta};
use crate::store::{Checkpoint, Store, PAGE};

/// The longest key.
pub const MAX_KEY: usize = 4096;
/// A leaf that has to be split is filled to this many bytes, leaving room for later keys.
const FILL: usize = PAGE * 3 / 4;

/// What a checkpoint records: the pages and, for every leaf in key order, its first key, page
/// index and entry count.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DictMeta {
    pub pages: PagedMeta,
    pub leaves: Vec<(Vec<u8>, u32, u32)>,
    pub n: u32,
}

struct Leaf {
    first: Vec<u8>,
    page: u32,
    count: u32,
}

pub struct DiskDict {
    pages: PagedArray<u8>,
    leaves: Vec<Leaf>,
    /// The ids of the keys seen, new or looked up (the terms of a batch of writes repeat a
    /// lot): keys of up to `SHORT` bytes packed into a word, and the longer ones. Dropped by
    /// a checkpoint once it is larger than `SEEN_LIMIT`, unless everything is kept in memory
    /// anyway.
    short: FastMap<u64, u32>,
    long: FastMap<Box<[u8]>, u32>,
    /// In front of `short`, for `intern`: `FRONT` places, each remembering the last short key
    /// that hashed to it. The terms a text uses most are found here without leaving the
    /// processor's cache (the big table is tens of megabytes for a large vocabulary).
    /// Allocated at the first use.
    front: Vec<(u64, u32)>,
    /// The keys added since the last checkpoint, in id order (the last of them has id
    /// `n - 1`).
    fresh: Vec<Box<[u8]>>,
    /// Bytes of the tables above, and of the keys in `fresh`.
    seen_bytes: usize,
    fresh_bytes: usize,
    keep: bool,
    n: u32,
}

/// Under a memory budget, the tables of seen keys are dropped by the checkpoint that finds
/// them larger than this.
const SEEN_LIMIT: usize = 4 << 20;

/// The longest key packed into a word.
const SHORT: usize = 7;
/// Places of the front table (a power of two; 16 bytes each).
const FRONT: usize = 1 << 16;
/// No id.
const NO_ID: u32 = u32::MAX;

#[inline]
fn front_place(k: u64) -> usize {
    (crate::hash::mix(k) >> 48) as usize & (FRONT - 1)
}

/// A key of up to `SHORT` bytes as a word: its bytes and, in the last byte, its length.
#[inline]
fn packed(key: &[u8]) -> Option<u64> {
    if key.len() > SHORT {
        return None;
    }
    let mut b = [0u8; 8];
    b[..key.len()].copy_from_slice(key);
    b[7] = key.len() as u8;
    Some(u64::from_le_bytes(b))
}

fn entry_size(key: &[u8]) -> usize {
    2 + 2 + 4 + key.len()
}

fn encode(entries: &[(Vec<u8>, u32)]) -> Vec<u8> {
    let mut out = vec![0u8; PAGE];
    out[0..2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut pos = 2 + 2 * entries.len();
    for (i, (k, id)) in entries.iter().enumerate() {
        out[2 + 2 * i..4 + 2 * i].copy_from_slice(&(pos as u16).to_le_bytes());
        out[pos..pos + 2].copy_from_slice(&(k.len() as u16).to_le_bytes());
        out[pos + 2..pos + 6].copy_from_slice(&id.to_le_bytes());
        out[pos + 6..pos + 6 + k.len()].copy_from_slice(k);
        pos += 6 + k.len();
    }
    debug_assert!(pos <= PAGE);
    out
}

fn entry(page: &[u8], i: usize) -> (&[u8], u32) {
    let off = u16::from_le_bytes([page[2 + 2 * i], page[3 + 2 * i]]) as usize;
    let klen = u16::from_le_bytes([page[off], page[off + 1]]) as usize;
    let id = u32::from_le_bytes(page[off + 2..off + 6].try_into().unwrap());
    (&page[off + 6..off + 6 + klen], id)
}

fn count(page: &[u8]) -> usize {
    u16::from_le_bytes([page[0], page[1]]) as usize
}

fn decode(page: &[u8]) -> Vec<(Vec<u8>, u32)> {
    (0..count(page)).map(|i| entry(page, i)).map(|(k, id)| (k.to_vec(), id)).collect()
}

fn search(page: &[u8], key: &[u8]) -> Option<u32> {
    let (mut lo, mut hi) = (0usize, count(page));
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (k, id) = entry(page, mid);
        match k.cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(id),
        }
    }
    None
}

impl DiskDict {
    pub fn new(store: Arc<Store>, keep: bool) -> Self {
        DiskDict { pages: PagedArray::new(store, PAGE, keep), leaves: Vec::new(), short: FastMap::default(), long: FastMap::default(), front: Vec::new(), fresh: Vec::new(), seen_bytes: 0, fresh_bytes: 0, keep, n: 0 }
    }

    pub fn restore(store: Arc<Store>, meta: &DictMeta, keep: bool) -> Self {
        DiskDict {
            pages: PagedArray::restore(store, &meta.pages, keep),
            leaves: meta.leaves.iter().map(|(first, page, count)| Leaf { first: first.clone(), page: *page, count: *count }).collect(),
            short: FastMap::default(),
            long: FastMap::default(),
            front: Vec::new(),
            fresh: Vec::new(),
            seen_bytes: 0,
            fresh_bytes: 0,
            keep,
            n: meta.n,
        }
    }

    /// Only after `flush`.
    pub fn meta(&self) -> DictMeta {
        debug_assert!(self.fresh.is_empty(), "meta is taken after flush");
        DictMeta { pages: self.pages.meta(), leaves: self.leaves.iter().map(|l| (l.first.clone(), l.page, l.count)).collect(), n: self.n }
    }

    /// Keys in the dictionary (ids are 0..len).
    pub fn len(&self) -> usize {
        self.n as usize
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Leaf pages.
    pub fn pages(&self) -> usize {
        self.pages.pages()
    }

    /// Give every page back to the store (the dictionary is being dropped).
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        self.pages.release(cp);
        self.leaves.clear();
        self.forget();
        self.fresh.clear();
        self.fresh_bytes = 0;
        self.n = 0;
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        self.pages.set_keep(keep);
    }

    /// Bytes in memory: the leaf index, the fresh keys and any pages held.
    pub fn resident_bytes(&self) -> usize {
        self.pages.resident_bytes() + self.leaves.iter().map(|l| l.first.len() + 40).sum::<usize>() + self.fresh_bytes + self.seen_bytes
    }

    /// Bytes only a checkpoint can drop: the new keys.
    pub fn fresh_bytes(&self) -> usize {
        self.fresh_bytes
    }

    fn forget(&mut self) {
        self.short = FastMap::default();
        self.long = FastMap::default();
        self.front = Vec::new();
        self.seen_bytes = 0;
    }

    fn seen(&self, key: &[u8]) -> Option<u32> {
        match packed(key) {
            Some(k) => self.short.get(&k).copied(),
            None => self.long.get(key).copied(),
        }
    }

    fn remember(&mut self, key: &[u8], id: u32) {
        match packed(key) {
            Some(k) => {
                self.short.insert(k, id);
                self.seen_bytes += 24;
            }
            None => {
                self.long.insert(key.into(), id);
                self.seen_bytes += key.len() + 56;
            }
        }
    }

    fn leaf_of(&self, key: &[u8]) -> usize {
        self.leaves.partition_point(|l| l.first.as_slice() <= key).saturating_sub(1)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<u32>> {
        if let Some(id) = self.seen(key) {
            return Ok(Some(id));
        }
        self.stored(key)
    }

    /// The key's id as the leaves record it.
    fn stored(&self, key: &[u8]) -> Result<Option<u32>> {
        if self.leaves.is_empty() {
            return Ok(None);
        }
        let leaf = &self.leaves[self.leaf_of(key)];
        let page = self.pages.page(leaf.page as usize)?;
        Ok(search(&page, key))
    }

    /// The key's id, assigning the next one to a new key.
    pub fn intern(&mut self, key: &[u8]) -> Result<u32> {
        let short = packed(key);
        if let Some(k) = short {
            if self.front.is_empty() {
                self.front = vec![(0, NO_ID); FRONT];
                self.seen_bytes += FRONT * 16;
            }
            let place = front_place(k);
            let (fk, id) = self.front[place];
            if fk == k && id != NO_ID {
                return Ok(id);
            }
            let id = self.intern_slow(key)?;
            self.front[place] = (k, id);
            return Ok(id);
        }
        self.intern_slow(key)
    }

    fn intern_slow(&mut self, key: &[u8]) -> Result<u32> {
        if let Some(id) = self.seen(key) {
            return Ok(id);
        }
        if let Some(id) = self.stored(key)? {
            self.remember(key, id);
            return Ok(id);
        }
        if key.len() > MAX_KEY {
            return Err(Error::Invalid(format!("key of {} bytes; the limit is {MAX_KEY}", key.len())));
        }
        let id = self.n;
        self.n += 1;
        self.remember(key, id);
        self.fresh.push(key.into());
        self.fresh_bytes += key.len() + 16;
        Ok(id)
    }

    /// Write the leaves that received new keys (and every dirty page) through the checkpoint.
    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        if !self.keep && self.seen_bytes > SEEN_LIMIT {
            self.forget();
        }
        self.fresh_bytes = 0;
        if !self.fresh.is_empty() {
            let first = self.n - self.fresh.len() as u32;
            let mut new: Vec<(Vec<u8>, u32)> = std::mem::take(&mut self.fresh).into_iter().enumerate().map(|(i, k)| (k.into_vec(), first + i as u32)).collect();
            new.sort();
            if self.leaves.is_empty() {
                self.rewrite(None, new)?;
            } else {
                let mut groups: Vec<Vec<(Vec<u8>, u32)>> = (0..self.leaves.len()).map(|_| Vec::new()).collect();
                for e in new {
                    let i = self.leaf_of(&e.0);
                    groups[i].push(e);
                }
                // last leaf first, so leaves inserted after a split never shift an unprocessed one
                for i in (0..self.leaves.len()).rev() {
                    let group = std::mem::take(&mut groups[i]);
                    if group.is_empty() {
                        continue;
                    }
                    let old = decode(&self.pages.page(self.leaves[i].page as usize)?);
                    let mut merged = Vec::with_capacity(old.len() + group.len());
                    let (mut a, mut b) = (old.into_iter().peekable(), group.into_iter().peekable());
                    loop {
                        match (a.peek(), b.peek()) {
                            (Some(x), Some(y)) => {
                                if x.0 <= y.0 {
                                    merged.push(a.next().unwrap());
                                } else {
                                    merged.push(b.next().unwrap());
                                }
                            }
                            (Some(_), None) => merged.push(a.next().unwrap()),
                            (None, Some(_)) => merged.push(b.next().unwrap()),
                            (None, None) => break,
                        }
                    }
                    self.rewrite(Some(i), merged)?;
                }
            }
        }
        self.pages.flush(cp)
    }

    /// Write `entries` (sorted) as leaf `at` (or as new leaves at the end when None),
    /// splitting into several leaves when they do not fit one page.
    fn rewrite(&mut self, at: Option<usize>, entries: Vec<(Vec<u8>, u32)>) -> Result<()> {
        let total = 2 + entries.iter().map(|(k, _)| entry_size(k)).sum::<usize>();
        let pieces: Vec<Vec<(Vec<u8>, u32)>> = if total <= PAGE && at.is_some() {
            vec![entries]
        } else {
            let mut pieces = Vec::new();
            let mut piece = Vec::new();
            let mut size = 2;
            for e in entries {
                if size + entry_size(&e.0) > FILL && !piece.is_empty() {
                    pieces.push(std::mem::take(&mut piece));
                    size = 2;
                }
                size += entry_size(&e.0);
                piece.push(e);
            }
            if !piece.is_empty() {
                pieces.push(piece);
            }
            pieces
        };
        let mut leaves = Vec::with_capacity(pieces.len());
        for (j, piece) in pieces.iter().enumerate() {
            let buf = encode(piece);
            let page = match (at, j) {
                (Some(i), 0) => {
                    let page = self.leaves[i].page;
                    self.pages.set(page as usize, &buf)?;
                    page
                }
                _ => {
                    let page = self.pages.rows() as u32;
                    self.pages.push(&buf)?;
                    page
                }
            };
            leaves.push(Leaf { first: piece[0].0.clone(), page, count: piece.len() as u32 });
        }
        match at {
            Some(i) => {
                self.leaves.splice(i..i + 1, leaves);
            }
            None => self.leaves.extend(leaves),
        }
        Ok(())
    }

    /// Every (key, id), in key order; a scan.
    #[cfg(test)]
    pub fn entries(&self) -> Result<Vec<(Vec<u8>, u32)>> {
        let mut out = Vec::new();
        for l in &self.leaves {
            out.extend(decode(&self.pages.page(l.page as usize)?));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;
    use std::collections::HashMap;

    #[test]
    fn keys_survive_flushes_splits_and_reopen() {
        for keep in [true, false] {
            let io: Arc<SimIo> = Arc::new(SimIo::new());
            let store = Arc::new(Store::create(io.clone(), 64).unwrap());
            let mut d = DiskDict::new(store.clone(), keep);
            let mut model: HashMap<Vec<u8>, u32> = HashMap::new();
            let mut x = 5u64;
            let mut rand = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            let mut seq = 0u64;
            for round in 0..6 {
                for _ in 0..8000 {
                    // mostly short CJK-like keys, some long ones, some repeats
                    let key = if rand() % 50 == 0 {
                        format!("long-{:0>200}", rand() % 1000).into_bytes()
                    } else if rand() % 4 == 0 && !model.is_empty() {
                        model.keys().nth((rand() as usize) % model.len()).unwrap().clone()
                    } else {
                        format!("k{}", rand() % 200_000).into_bytes()
                    };
                    let id = d.intern(&key).unwrap();
                    match model.get(&key) {
                        Some(&old) => assert_eq!(old, id),
                        None => {
                            assert_eq!(id as usize, model.len());
                            model.insert(key, id);
                        }
                    }
                }
                let mut cp = store.checkpoint();
                d.flush(&mut cp).unwrap();
                seq += 1;
                let rel = cp.finish(&postcard::to_allocvec(&d.meta()).unwrap(), seq).unwrap();
                store.release(rel);
                assert_eq!(d.fresh_bytes(), 0);
                for (k, &id) in &model {
                    assert_eq!(d.get(k).unwrap(), Some(id), "round {round}");
                }
                assert_eq!(d.get(b"absent").unwrap(), None);
                let entries = d.entries().unwrap();
                assert_eq!(entries.len(), model.len());
                assert!(entries.windows(2).all(|w| w[0].0 < w[1].0), "leaves are sorted and disjoint");
                assert!(d.leaves.windows(2).all(|w| w[0].first < w[1].first));
            }
            assert!(d.leaves.len() > 20, "{} leaves", d.leaves.len());
            let store2 = Arc::new(Store::open(io, 64).unwrap());
            let meta: DictMeta = postcard::from_bytes(&store2.read_blob(store2.snapshot()).unwrap()).unwrap();
            let d2 = DiskDict::restore(store2, &meta, keep);
            assert_eq!(d2.len(), model.len());
            for (k, &id) in &model {
                assert_eq!(d2.get(k).unwrap(), Some(id));
            }
            if !keep {
                assert!(d2.resident_bytes() < 64 * 1024, "{} bytes resident for {} keys", d2.resident_bytes(), model.len());
            }
        }
    }
}

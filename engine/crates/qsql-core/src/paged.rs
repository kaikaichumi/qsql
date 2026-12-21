//! Fixed-size rows kept in pages. A page written since the last checkpoint lives in memory;
//! the checkpoint writes it to the store, after which it is read through the store's pool
//! (paged mode, the memory budget) or kept in memory once loaded (resident mode).

use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::store::{BlobRef, Checkpoint, PageBuf, Pod, Store, PAGE};

/// What a checkpoint records about the array: rows, row length, and each page's location
/// (0 for a page never written).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PagedMeta {
    pub rows: u64,
    pub row: u32,
    pub pages: Vec<u32>,
}

struct Slot<T> {
    disk: u32,
    mem: OnceLock<Box<[T]>>,
    dirty: bool,
}

pub struct PagedArray<T: Pod> {
    row: usize,
    per_page: usize,
    rows: usize,
    slots: Vec<Slot<T>>,
    keep: bool,
    store: Arc<Store>,
}

/// A row or a page: a slice in memory or a pinned pool page.
pub enum Row<'a, T: Pod> {
    Mem(&'a [T]),
    Pooled(PageBuf, usize, usize),
}

impl<T: Pod> Deref for Row<'_, T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Row::Mem(s) => s,
            Row::Pooled(p, off, len) => &p.as_slice::<T>()[*off..*off + *len],
        }
    }
}

/// Pages read together by `page_seq` when they are consecutive on disk (256 KiB).
const READ_AHEAD: u32 = 16;
/// While the blobs an array's rows name are moved (`settle_blobs`), the changed pages are
/// written every time there are this many: under a memory budget they are not all held.
pub const SETTLE_FLUSH: usize = 256;

static ZERO: [u64; PAGE / 8] = [0; PAGE / 8];

fn zero_page<T: Pod>() -> &'static [T] {
    let n = PAGE / std::mem::size_of::<T>();
    // SAFETY: the static is 8-aligned and all zero bits, valid for any Pod
    unsafe { std::slice::from_raw_parts(ZERO.as_ptr() as *const T, n) }
}

fn page_bytes<T: Pod>(b: &[T]) -> &[u8] {
    // SAFETY: Pod rows are plain bytes; the length is the byte size
    unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, std::mem::size_of_val(b)) }
}

impl<T: Pod> PagedArray<T> {
    /// `row` elements per row; rows must fit in a page.
    pub fn new(store: Arc<Store>, row: usize, keep: bool) -> Self {
        assert!(row > 0 && row * std::mem::size_of::<T>() <= PAGE, "a row must fit in one page");
        PagedArray { row, per_page: PAGE / (row * std::mem::size_of::<T>()), rows: 0, slots: Vec::new(), keep, store }
    }

    pub fn restore(store: Arc<Store>, meta: &PagedMeta, keep: bool) -> Self {
        let mut a = Self::new(store, meta.row as usize, keep);
        a.rows = meta.rows as usize;
        a.slots = meta.pages.iter().map(|&disk| Slot { disk, mem: OnceLock::new(), dirty: false }).collect();
        a
    }

    pub fn meta(&self) -> PagedMeta {
        PagedMeta { rows: self.rows as u64, row: self.row as u32, pages: self.slots.iter().map(|s| s.disk).collect() }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn row_len(&self) -> usize {
        self.row
    }

    pub fn keeps(&self) -> bool {
        self.keep
    }

    pub fn rows_per_page(&self) -> usize {
        self.per_page
    }

    pub fn pages(&self) -> usize {
        self.slots.len()
    }

    /// Keep loaded pages in memory (resident) or not (paged); switching to paged drops the
    /// clean pages held so far.
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        if !keep {
            for s in &mut self.slots {
                if !s.dirty {
                    s.mem = OnceLock::new();
                }
            }
        }
    }

    /// Bytes of pages held in memory, plus the page table itself (a few words per page).
    pub fn resident_bytes(&self) -> usize {
        self.slots.iter().filter(|s| s.mem.get().is_some()).count() * PAGE + self.slots.len() * std::mem::size_of::<Slot<T>>()
    }

    #[inline]
    pub fn locate(&self, i: usize) -> (usize, usize) {
        (i / self.per_page, (i % self.per_page) * self.row)
    }

    fn fresh_page() -> Box<[T]> {
        vec![T::default(); PAGE / std::mem::size_of::<T>()].into_boxed_slice()
    }

    fn load(&self, s: &Slot<T>) -> Result<PageBuf> {
        self.store.page(s.disk)
    }

    /// The whole page `p` (all of its rows, written or not).
    pub fn page(&self, p: usize) -> Result<Row<'_, T>> {
        let s = &self.slots[p];
        if let Some(m) = s.mem.get() {
            return Ok(Row::Mem(&m[..self.per_page * self.row]));
        }
        if s.disk == 0 {
            return Ok(Row::Mem(&zero_page::<T>()[..self.per_page * self.row]));
        }
        let buf = self.load(s)?;
        if self.keep {
            let b: Box<[T]> = buf.as_slice::<T>()[..PAGE / std::mem::size_of::<T>()].to_vec().into_boxed_slice();
            let _ = s.mem.set(b);
            return Ok(Row::Mem(&s.mem.get().unwrap()[..self.per_page * self.row]));
        }
        Ok(Row::Pooled(buf, 0, self.per_page * self.row))
    }

    /// The whole page `p` for a reader that will go on to the following pages: pages that
    /// follow it on disk are read along with it (up to `READ_AHEAD`), so a scan reads in
    /// larger pieces than a random lookup.
    pub fn page_seq(&self, p: usize) -> Result<Row<'_, T>> {
        let s = &self.slots[p];
        if s.mem.get().is_some() || s.disk == 0 || self.keep {
            return self.page(p);
        }
        let mut n = 1u32;
        while (p + n as usize) < self.slots.len() && n < READ_AHEAD {
            let next = &self.slots[p + n as usize];
            if next.mem.get().is_some() || next.disk != s.disk + n {
                break;
            }
            n += 1;
        }
        let buf = self.store.page_run(s.disk, n)?;
        Ok(Row::Pooled(buf, 0, self.per_page * self.row))
    }

    /// Row `i`.
    #[inline]
    pub fn row(&self, i: usize) -> Result<Row<'_, T>> {
        debug_assert!(i < self.rows);
        let (p, off) = self.locate(i);
        let s = &self.slots[p];
        if let Some(m) = s.mem.get() {
            return Ok(Row::Mem(&m[off..off + self.row]));
        }
        if s.disk == 0 {
            return Ok(Row::Mem(&zero_page::<T>()[..self.row]));
        }
        let buf = self.load(s)?;
        if self.keep {
            let b: Box<[T]> = buf.as_slice::<T>()[..PAGE / std::mem::size_of::<T>()].to_vec().into_boxed_slice();
            let _ = s.mem.set(b);
            return Ok(Row::Mem(&s.mem.get().unwrap()[off..off + self.row]));
        }
        Ok(Row::Pooled(buf, off, self.row))
    }

    /// Row `i` for writing: its page comes into memory and is marked dirty.
    pub fn row_mut(&mut self, i: usize) -> Result<&mut [T]> {
        debug_assert!(i < self.rows);
        let (p, off) = self.locate(i);
        let row = self.row;
        if self.slots[p].mem.get().is_none() {
            let b = if self.slots[p].disk == 0 {
                Self::fresh_page()
            } else {
                let buf = self.load(&self.slots[p])?;
                buf.as_slice::<T>()[..PAGE / std::mem::size_of::<T>()].to_vec().into_boxed_slice()
            };
            let _ = self.slots[p].mem.set(b);
        }
        let s = &mut self.slots[p];
        s.dirty = true;
        Ok(&mut s.mem.get_mut().unwrap()[off..off + row])
    }

    pub fn set(&mut self, i: usize, data: &[T]) -> Result<()> {
        assert_eq!(data.len(), self.row);
        self.row_mut(i)?.copy_from_slice(data);
        Ok(())
    }

    /// Append a row.
    pub fn push(&mut self, data: &[T]) -> Result<()> {
        let i = self.rows;
        if i / self.per_page >= self.slots.len() {
            let s = Slot { disk: 0, mem: OnceLock::new(), dirty: true };
            let _ = s.mem.set(Self::fresh_page());
            self.slots.push(s);
        }
        self.rows += 1;
        self.set(i, data)
    }

    /// Write every dirty page through the checkpoint; the old copies are released with it.
    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for s in &mut self.slots {
            if !s.dirty {
                continue;
            }
            let m = s.mem.get().expect("a dirty page is in memory");
            let new = cp.page(page_bytes(m))?;
            if s.disk != 0 {
                cp.release_pages(s.disk, 1);
            }
            s.disk = new;
            s.dirty = false;
            if !self.keep {
                s.mem = OnceLock::new();
            }
        }
        if cp.compacting() {
            // the pages written before, where they lie at the end of the file
            for s in &mut self.slots {
                if s.disk != 0 {
                    s.disk = cp.settle_page(s.disk)?;
                }
            }
        }
        Ok(())
    }

    /// Write the dirty pages before page `below` through the checkpoint, as `flush` does:
    /// for whoever fills or rewrites an array from its first page on within one checkpoint,
    /// and under a memory budget must not keep all of it in memory until the end.
    pub fn flush_below(&mut self, cp: &mut Checkpoint<'_>, below: usize) -> Result<()> {
        let below = below.min(self.slots.len());
        for s in &mut self.slots[..below] {
            if !s.dirty {
                continue;
            }
            let m = s.mem.get().expect("a dirty page is in memory");
            let new = cp.page(page_bytes(m))?;
            if s.disk != 0 {
                cp.release_pages(s.disk, 1);
            }
            s.disk = new;
            s.dirty = false;
            if !self.keep {
                s.mem = OnceLock::new();
            }
        }
        Ok(())
    }

    /// Give page `p` back to the store; it reads as zeros until it is written again.
    pub fn drop_page(&mut self, p: usize, cp: &mut Checkpoint<'_>) {
        let s = &mut self.slots[p];
        if s.disk != 0 {
            cp.release_pages(s.disk, 1);
            s.disk = 0;
        }
        s.mem = OnceLock::new();
        s.dirty = false;
    }

    /// End the array before page `pages`: the pages from there on go back to the store.
    pub fn cut(&mut self, pages: usize, cp: &mut Checkpoint<'_>) {
        for p in pages..self.slots.len() {
            self.drop_page(p, cp);
        }
        self.slots.truncate(pages);
        self.rows = self.rows.min(pages * self.per_page);
    }

    /// Pages the array has in the file.
    pub fn written(&self) -> usize {
        self.slots.iter().filter(|s| s.disk != 0).count()
    }

    /// Give every page back to the store (the array is being dropped) and empty the array.
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        for s in &self.slots {
            if s.disk != 0 {
                cp.release_pages(s.disk, 1);
            }
        }
        self.slots.clear();
        self.rows = 0;
    }

    /// Pages written since the last flush, for tests of flush behaviour.
    #[cfg(test)]
    pub fn dirty_pages(&self) -> usize {
        self.slots.iter().filter(|s| s.dirty).count()
    }
}

impl PagedArray<u32> {
    /// While compacting: the blobs whose addresses stand at the words `at` of the rows that
    /// `holds` them are written lower down where they lie at the end of the file, and the
    /// rows say where. Returns how many moved.
    pub fn settle_blobs(&mut self, cp: &mut Checkpoint<'_>, at: &[usize], holds: impl Fn(&[u32]) -> bool) -> Result<u64> {
        if !cp.compacting() {
            return Ok(0);
        }
        let (per, w) = (self.per_page, self.row);
        let (mut moved, mut unwritten) = (0u64, 0usize);
        for p in 0..self.slots.len() {
            let n = per.min(self.rows - p * per);
            let mut changed: Vec<(usize, usize, BlobRef)> = Vec::new();
            {
                let page = self.page_seq(p)?;
                for i in 0..n {
                    let row = &page[i * w..(i + 1) * w];
                    if !holds(row) {
                        continue;
                    }
                    for &a in at {
                        let old = BlobRef::from_words(&row[a..a + 4]);
                        if cp.unsettled(old) {
                            let new = cp.settle_blob(old)?;
                            if new != old {
                                changed.push((p * per + i, a, new));
                            }
                        }
                    }
                }
            }
            if changed.is_empty() {
                continue;
            }
            moved += changed.len() as u64;
            for (i, a, new) in changed {
                new.to_words(&mut self.row_mut(i)?[a..a + 4]);
            }
            unwritten += 1;
            if unwritten == SETTLE_FLUSH {
                self.flush(cp)?;
                unwritten = 0;
            }
        }
        Ok(moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;

    #[test]
    fn rows_survive_flush_and_reopen_in_both_modes() {
        for keep in [true, false] {
            let io: Arc<SimIo> = Arc::new(SimIo::new());
            let store = Arc::new(Store::create(io.clone(), 64).unwrap());
            let mut a: PagedArray<f32> = PagedArray::new(store.clone(), 1000, keep);
            for i in 0..50 {
                let row: Vec<f32> = (0..1000).map(|j| (i * 1000 + j) as f32).collect();
                a.push(&row).unwrap();
            }
            assert_eq!(a.rows(), 50);
            assert_eq!(a.dirty_pages(), 13);
            let mut cp = store.checkpoint();
            a.flush(&mut cp).unwrap();
            let meta = postcard::to_allocvec(&a.meta()).unwrap();
            let rel = cp.finish(&meta, 1).unwrap();
            store.release(rel);
            assert_eq!(a.dirty_pages(), 0);
            assert_eq!(a.row(7).unwrap()[3], 7003.0);
            a.set(7, &vec![-1.0; 1000]).unwrap();
            assert_eq!(a.dirty_pages(), 1);
            assert_eq!(a.row(7).unwrap()[3], -1.0);
            assert_eq!(a.row(8).unwrap()[0], 8000.0);
            let mut cp = store.checkpoint();
            a.flush(&mut cp).unwrap();
            let meta = postcard::to_allocvec(&a.meta()).unwrap();
            let rel = cp.finish(&meta, 2).unwrap();
            store.release(rel);

            let store2 = Arc::new(Store::open(io, 64).unwrap());
            let meta: PagedMeta = postcard::from_bytes(&store2.read_blob(store2.snapshot()).unwrap()).unwrap();
            let b: PagedArray<f32> = PagedArray::restore(store2.clone(), &meta, keep);
            assert_eq!(b.rows(), 50);
            assert_eq!(b.row(7).unwrap()[3], -1.0);
            assert_eq!(b.row(49).unwrap()[999], 49999.0);
            assert_eq!(b.page(12).unwrap()[1000], 49000.0);
            if keep {
                assert!(b.resident_bytes() >= 2 * PAGE);
            } else {
                assert!(b.resident_bytes() < PAGE, "only the page table: {}", b.resident_bytes());
            }
        }
    }
}

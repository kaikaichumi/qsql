//! The vectors of a table's rows, kept apart from the rows (0.14.0).
//!
//! A vector is the longest thing in most rows that have one: 4 KiB for 1,024 numbers, where
//! the rest of the row takes some hundred bytes. It used to lie in the row, behind its leaf
//! in a blob (16 KiB for a vector of 2,048 numbers, which just does not fit half a page), and
//! once more in every retrieval index over the column, which looks vectors up by number.
//! Now it lies once, in an array of the table's vectors of that length; the row holds its
//! number there (`value::encode_apart`), and so does an index for each of its chunks (see
//! `state::Vectors`). A scan of the other columns reads nothing of the vectors.
//!
//! The log holds the rows whole, so the numbers are nobody's business but the file's: a
//! replica, or a replay, gives its own. A row that is written again with the vector it had
//! keeps the number: an index that has no reason to be changed by such a write goes on
//! naming the right vector.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paged::{PagedArray, PagedMeta, Row};
use crate::store::{Checkpoint, Store, PAGE};

/// The longest vector kept apart: one that fills a page. A longer one stays in its row.
pub const LONGEST: usize = PAGE / 4;
/// No vector.
pub const NONE: u32 = u32::MAX;

/// The vectors of one length of a table, by number: the table's, and read as well by the
/// indexes over them. The lock is one that nobody waits for: a commit and a checkpoint change
/// the array while they hold the whole state (`Core::state`) to themselves, and whoever reads
/// it holds the state with other readers.
pub type Shared = Arc<RwLock<PagedArray<f32>>>;

fn read(a: &Shared) -> RwLockReadGuard<'_, PagedArray<f32>> {
    a.read().unwrap_or_else(PoisonError::into_inner)
}

fn write(a: &Shared) -> RwLockWriteGuard<'_, PagedArray<f32>> {
    a.write().unwrap_or_else(PoisonError::into_inner)
}

/// The vectors of one length.
struct Array {
    rows: Shared,
    /// The numbers nothing refers to, given out again from the lowest.
    free: RoaringBitmap,
    /// Pages of which a vector was let go since the last checkpoint: one that holds nothing
    /// else goes back to the store with it.
    left: BTreeSet<usize>,
}

impl Array {
    fn new(store: &Arc<Store>, dim: u32, keep: bool) -> Self {
        Array { rows: Arc::new(RwLock::new(PagedArray::new(store.clone(), dim as usize, keep))), free: RoaringBitmap::new(), left: BTreeSet::new() }
    }

    fn held(&self) -> usize {
        read(&self.rows).rows() - self.free.len() as usize
    }

    /// Whether nothing on page `p` of `rows` is in use.
    fn is_empty(free: &RoaringBitmap, rows: &PagedArray<f32>, p: usize) -> bool {
        let per = rows.rows_per_page();
        let (from, to) = (p * per, ((p + 1) * per).min(rows.rows()));
        (from..to).all(|n| free.contains(n as u32))
    }
}

/// What a checkpoint records of an array.
#[derive(Serialize, Deserialize)]
pub struct ArrayMeta {
    dim: u32,
    rows: PagedMeta,
    /// `Array::free`, serialized; empty for none.
    free: Vec<u8>,
}

/// The vectors of a table, by their length.
pub struct Arrays {
    store: Arc<Store>,
    keep: bool,
    by: BTreeMap<u32, Array>,
    /// Why a vector could not be read, for the error of the row that was being decoded.
    failed: Mutex<Option<Error>>,
}

impl Arrays {
    pub fn new(store: Arc<Store>, keep: bool) -> Self {
        Arrays { store, keep, by: BTreeMap::new(), failed: Mutex::default() }
    }

    /// Whether a vector of this length is kept apart.
    pub fn takes(dim: usize) -> bool {
        (1..=LONGEST).contains(&dim)
    }

    /// The vectors of one length, for an index over them.
    pub fn share(&mut self, dim: u32) -> Shared {
        self.by.entry(dim).or_insert_with(|| Array::new(&self.store, dim, self.keep)).rows.clone()
    }

    /// Call `f` with the vector under a number.
    fn with<T>(&self, dim: u32, number: u32, f: impl FnOnce(&[f32]) -> T) -> Result<T> {
        if let Some(a) = self.by.get(&dim).filter(|a| !a.free.contains(number)) {
            let rows = read(&a.rows);
            if (number as usize) < rows.rows() {
                return Ok(f(&rows.row(number as usize)?));
            }
        }
        Err(Error::Corrupt("vectors".into(), format!("a row refers to vector {number} of {dim} dimensions, which is not there")))
    }

    /// The vector a row refers to. None where it cannot be read: `why` then says why.
    pub fn get(&self, dim: u32, number: u32) -> Option<Vec<f32>> {
        match self.with(dim, number, <[f32]>::to_vec) {
            Ok(v) => Some(v),
            Err(e) => {
                *self.failed.lock().unwrap() = Some(e);
                None
            }
        }
    }

    pub fn why(&self) -> Option<Error> {
        self.failed.lock().unwrap().take()
    }

    /// Whether `v` is the vector under this number, to the bit.
    pub fn is(&self, dim: u32, number: u32, v: &[f32]) -> Result<bool> {
        self.with(dim, number, |have| same(have, v))
    }

    /// Keep a vector; its number.
    pub fn add(&mut self, v: &[f32]) -> Result<u32> {
        let dim = v.len() as u32;
        let a = self.by.entry(dim).or_insert_with(|| Array::new(&self.store, dim, self.keep));
        let mut rows = write(&a.rows);
        if let Some(n) = a.free.min() {
            rows.set(n as usize, v)?;
            a.free.remove(n);
            return Ok(n);
        }
        let n = rows.rows();
        if n >= NONE as usize {
            return Err(Error::Invalid("a table holds at most 4,294,967,295 vectors of one length".into()));
        }
        rows.push(v)?;
        Ok(n as u32)
    }

    /// The vector is in no row any more.
    pub fn let_go(&mut self, dim: u32, number: u32) {
        if let Some(a) = self.by.get_mut(&dim) {
            a.free.insert(number);
            a.left.insert(number as usize / read(&a.rows).rows_per_page());
        }
    }

    /// Write what changed. A page without a vector in use goes back to the store.
    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        for a in self.by.values_mut() {
            let mut rows = write(&a.rows);
            for p in std::mem::take(&mut a.left) {
                if p < rows.pages() && Array::is_empty(&a.free, &rows, p) {
                    rows.drop_page(p, cp);
                }
            }
            while rows.pages() > 0 && Array::is_empty(&a.free, &rows, rows.pages() - 1) {
                let last = rows.pages() - 1;
                rows.cut(last, cp);
                a.free.remove_range(rows.rows() as u32..);
            }
            rows.flush(cp)?;
        }
        Ok(())
    }

    /// Only after `flush`.
    pub fn meta(&self) -> Result<Vec<ArrayMeta>> {
        let meta = |(&dim, a): (&u32, &Array)| {
            let mut free = Vec::new();
            if !a.free.is_empty() {
                a.free.serialize_into(&mut free).map_err(|e| Error::Storage(e.to_string()))?;
            }
            Ok(ArrayMeta { dim, rows: read(&a.rows).meta(), free })
        };
        self.by.iter().map(meta).collect()
    }

    pub fn restore(store: Arc<Store>, meta: Vec<ArrayMeta>, keep: bool) -> Result<Self> {
        let bad = |why: String| Error::Corrupt("snapshot".into(), format!("the vectors of a table: {why}"));
        let mut out = Arrays::new(store.clone(), keep);
        for m in meta {
            if m.rows.row != m.dim || !Self::takes(m.dim as usize) {
                return Err(bad(format!("an array of {} numbers a row for vectors of {}", m.rows.row, m.dim)));
            }
            let free = match m.free.as_slice() {
                [] => RoaringBitmap::new(),
                bytes => RoaringBitmap::deserialize_from(bytes).map_err(|e| bad(e.to_string()))?,
            };
            let rows = PagedArray::restore(store.clone(), &m.rows, keep);
            if free.max().is_some_and(|n| n as usize >= rows.rows()) {
                return Err(bad("a free number beyond the last".into()));
            }
            out.by.insert(m.dim, Array { rows: Arc::new(RwLock::new(rows)), free, left: BTreeSet::new() });
        }
        Ok(out)
    }

    /// Move the last vectors into the free places before them where that empties pages worth
    /// the trouble (`VACUUM`), and say which number became which, by the length of the
    /// vectors. The rows and the indexes that name them are to be changed with it.
    pub fn pack(&mut self) -> Result<HashMap<(u32, u32), u32>> {
        let mut moved = HashMap::new();
        for (&dim, a) in &mut self.by {
            let held = a.held();
            let mut rows = write(&a.rows);
            let per = rows.rows_per_page();
            let needed = held.div_ceil(per);
            let used = (0..rows.pages()).filter(|&p| !Array::is_empty(&a.free, &rows, p)).count();
            if used - needed <= needed / 64 {
                continue;
            }
            for n in held..rows.rows() {
                if a.free.contains(n as u32) {
                    continue;
                }
                let to = a.free.min().expect("as many free places before `held` as vectors after it");
                let v = rows.row(n)?.to_vec();
                rows.set(to as usize, &v)?;
                a.free.remove(to);
                a.free.insert(n as u32);
                a.left.insert(n / per);
                moved.insert((dim, n as u32), to);
            }
        }
        Ok(moved)
    }

    /// Give every page back to the store: the table is being dropped.
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        self.by.values().for_each(|a| write(&a.rows).release(cp));
        self.by.clear();
    }

    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
        self.by.values().for_each(|a| write(&a.rows).set_keep(keep));
    }

    pub fn resident_bytes(&self) -> usize {
        self.by.values().map(|a| read(&a.rows).resident_bytes() + a.free.serialized_size() + a.left.len() * 16).sum()
    }

    /// Bytes only a checkpoint can drop; not known where loaded pages are kept as well.
    pub fn dirty_bytes(&self) -> usize {
        if self.keep {
            0
        } else {
            self.resident_bytes()
        }
    }

    /// (pages, vectors) as of the last checkpoint.
    pub fn storage(&self) -> (u64, u64) {
        self.by.values().fold((0, 0), |(p, n), a| (p + read(&a.rows).written() as u64, n + a.held() as u64))
    }

    /// Hold the numbers the rows have against the arrays: each vector in use is in one row.
    pub fn check(&self, refs: impl Iterator<Item = (u32, u32)>) -> std::result::Result<(), String> {
        let mut seen: BTreeMap<u32, RoaringBitmap> = BTreeMap::new();
        for (dim, n) in refs {
            self.with(dim, n, |_| ()).map_err(|e| e.to_string())?;
            if !seen.entry(dim).or_default().insert(n) {
                return Err(format!("two rows have the vector {n} of {dim} dimensions"));
            }
        }
        for (dim, a) in &self.by {
            let in_rows = seen.get(dim).map_or(0, |s| s.len() as usize);
            if in_rows != a.held() {
                return Err(format!("{} vectors of {dim} dimensions are kept and {in_rows} are in rows", a.held()));
            }
        }
        Ok(())
    }
}

/// Whether two vectors are the same to the bit (0.0 and -0.0 are two, a NaN is itself).
pub fn same(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Vectors by the slot of their chunk.
pub trait BySlot: Sync {
    fn row(&self, slot: usize) -> Result<Row<'_, f32>>;
}

impl BySlot for PagedArray<f32> {
    fn row(&self, slot: usize) -> Result<Row<'_, f32>> {
        PagedArray::row(self, slot)
    }
}

/// The vectors of a retrieval space, by the slots of its chunks.
pub enum Vectors {
    /// Its own: what a model made of the chunks, or the document API was given.
    Own(PagedArray<f32>),
    /// Those of a column of the table it indexes: per slot the vector's number there, NONE
    /// for a chunk without one.
    OfRows { numbers: PagedArray<u32>, rows: Shared },
}

impl Vectors {
    pub fn of_rows(store: Arc<Store>, rows: Shared, keep: bool) -> Self {
        Vectors::OfRows { numbers: PagedArray::new(store, 1, keep), rows }
    }

    pub fn are_of_rows(&self) -> bool {
        matches!(self, Vectors::OfRows { .. })
    }

    /// How many slots there are.
    pub fn slots(&self) -> usize {
        match self {
            Vectors::Own(a) => a.rows(),
            Vectors::OfRows { numbers, .. } => numbers.rows(),
        }
    }

    /// The vector of `slot`, which may be the next slot: itself, or the number it has in its
    /// table, where it has to be the same one.
    pub fn put(&mut self, slot: usize, vector: &[f32], number: u32) -> Result<()> {
        let next = slot == self.slots();
        match self {
            Vectors::Own(a) if next => a.push(vector),
            Vectors::Own(a) => a.set(slot, vector),
            Vectors::OfRows { numbers, rows } => {
                if number != NONE {
                    let rows = read(rows);
                    if number as usize >= rows.rows() || !same(&rows.row(number as usize)?, vector) {
                        return Err(Error::Corrupt("vectors".into(), format!("the vector {number} of a table is not the one its index was given")));
                    }
                }
                if next {
                    numbers.push(&[number])
                } else {
                    numbers.set(slot, &[number])
                }
            }
        }
    }

    /// The number of the vector of `slot` in its table; NONE without one, and for a space
    /// with vectors of its own.
    pub fn number(&self, slot: usize) -> Result<u32> {
        match self {
            Vectors::Own(_) => Ok(NONE),
            Vectors::OfRows { numbers, .. } => Ok(numbers.row(slot)?[0]),
        }
    }

    /// The table has moved vectors: `to` gives the new number of an old one.
    pub fn renumber(&mut self, to: &dyn Fn(u32) -> Option<u32>) -> Result<()> {
        if let Vectors::OfRows { numbers, .. } = self {
            for s in 0..numbers.rows() {
                let n = numbers.row(s)?[0];
                if let Some(new) = to(n) {
                    numbers.set(s, &[new])?;
                }
            }
        }
        Ok(())
    }

    pub fn reader(&self) -> Reader<'_> {
        match self {
            Vectors::Own(a) => Reader::Own(a),
            Vectors::OfRows { numbers, rows } => Reader::OfRows { numbers, rows: read(rows) },
        }
    }

    pub fn set_keep(&mut self, keep: bool) {
        match self {
            Vectors::Own(a) => a.set_keep(keep),
            Vectors::OfRows { numbers, .. } => numbers.set_keep(keep),
        }
    }

    /// Of what is the space's own: the table counts and writes its vectors.
    pub fn resident_bytes(&self) -> usize {
        match self {
            Vectors::Own(a) => a.resident_bytes(),
            Vectors::OfRows { numbers, .. } => numbers.resident_bytes(),
        }
    }

    pub fn pages(&self) -> usize {
        match self {
            Vectors::Own(a) => a.pages(),
            Vectors::OfRows { numbers, .. } => numbers.pages(),
        }
    }

    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        match self {
            Vectors::Own(a) => a.flush(cp),
            Vectors::OfRows { numbers, .. } => numbers.flush(cp),
        }
    }

    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        match self {
            Vectors::Own(a) => a.release(cp),
            Vectors::OfRows { numbers, .. } => numbers.release(cp),
        }
    }

    /// (the space's own vectors, the numbers of those of its table): one of them, and for
    /// the other an array without rows.
    pub fn meta(&self, width: usize) -> (PagedMeta, Option<PagedMeta>) {
        match self {
            Vectors::Own(a) => (a.meta(), None),
            Vectors::OfRows { numbers, .. } => (PagedMeta { rows: 0, row: width as u32, pages: Vec::new() }, Some(numbers.meta())),
        }
    }
}

/// `Vectors` being read: what a search holds while it goes on.
pub enum Reader<'a> {
    Own(&'a PagedArray<f32>),
    OfRows { numbers: &'a PagedArray<u32>, rows: RwLockReadGuard<'a, PagedArray<f32>> },
}

impl BySlot for Reader<'_> {
    fn row(&self, slot: usize) -> Result<Row<'_, f32>> {
        match self {
            Reader::Own(a) => a.row(slot),
            Reader::OfRows { numbers, rows } => {
                let n = numbers.row(slot)?[0];
                if n as usize >= rows.rows() {
                    return Err(Error::Corrupt("vectors".into(), format!("the chunk in slot {slot} has the vector {n} of its table, which is not there")));
                }
                rows.row(n as usize)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::SimIo;

    #[test]
    fn numbers_are_given_again_and_empty_pages_go_back() {
        for keep in [true, false] {
            let store = Arc::new(Store::create(Arc::new(SimIo::new()), 64).unwrap());
            let mut a = Arrays::new(store.clone(), keep);
            let v = |i: usize| vec![i as f32; 1000];
            for i in 0..40 {
                assert_eq!(a.add(&v(i)).unwrap(), i as u32);
            }
            assert_eq!(a.add(&[1.0, 2.0]).unwrap(), 0, "another length, another array");
            let save = |a: &mut Arrays, csn: u64| {
                let mut cp = store.checkpoint();
                a.flush(&mut cp).unwrap();
                let rel = cp.finish(&postcard::to_allocvec(&a.meta().unwrap()).unwrap(), csn).unwrap();
                store.release(rel);
            };
            save(&mut a, 1);
            assert_eq!(a.storage(), (11, 41));
            // four vectors a page: the second page is emptied, the third is not
            for n in [4, 5, 6, 7, 9, 38] {
                a.let_go(1000, n);
            }
            assert!(a.get(1000, 4).is_none() && a.why().is_some() && a.why().is_none());
            save(&mut a, 2);
            assert_eq!(a.storage(), (10, 35));
            assert_eq!(a.add(&v(100)).unwrap(), 4, "the lowest free number first");
            assert!(a.is(1000, 4, &v(100)).unwrap() && !a.is(1000, 4, &v(4)).unwrap());
            assert_eq!((a.get(1000, 8), a.get(1000, 39)), (Some(v(8)), Some(v(39))));
            // the last ones move into the free places, and the array ends there
            for n in 10..30 {
                a.let_go(1000, n);
            }
            let moved = a.pack().unwrap();
            assert_eq!(moved.len(), 9, "{moved:?}");
            assert!(moved.iter().all(|(&(dim, from), &to)| dim == 1000 && to < from));
            save(&mut a, 3);
            assert!(a.pack().unwrap().is_empty());
            for (from, want) in [(30usize, 30usize), (39, 39), (0, 0), (4, 100), (8, 8)] {
                let n = moved.get(&(1000, from as u32)).copied().unwrap_or(from as u32);
                assert_eq!(a.get(1000, n), Some(v(want)), "{from} -> {n}");
            }
            let bytes = postcard::to_allocvec(&a.meta().unwrap()).unwrap();
            let b = Arrays::restore(store.clone(), postcard::from_bytes(&bytes).unwrap(), keep).unwrap();
            assert_eq!(b.storage(), a.storage());
            assert_eq!(b.get(1000, 8), Some(v(8)));
            assert_eq!(b.get(2, 0), Some(vec![1.0, 2.0]));
            b.check((0..15).map(|n| (1000, n)).chain([(2, 0)])).unwrap();
            assert!(b.check((0..14).map(|n| (1000, n)).chain([(2, 0)])).is_err());
            assert!(b.check((0..15).map(|n| (1000, n)).chain([(2, 0), (2, 0)])).is_err());
        }
    }
}

//! The rows of a space's terms (see `lexical::META_ROW`), by term number.
//!
//! Until E14 they were one array of rows of `META_ROW` words: 112 bytes a term. Most terms
//! of a collection occur in one, two or three chunks, and such a term's postings lie in its
//! row and fill a small part of it: of the 486,578 terms of 20,000 passages, 251,770 have
//! one posting and 111,017 two or three, and the rows took 52 MB of a file whose text is
//! 15 MB. A space made since E14 (`Sized`) keeps each row in the narrowest of four arrays
//! that holds it, and one word per term that says where. A term without postings has no row
//! at all. The rows read and written through here are the same `META_ROW` words as before:
//! nothing in `lexical` knows the difference.

use serde::{Deserialize, Serialize};
use std::ops::Deref;
use std::sync::Arc;

use crate::error::Result;
use crate::lexical::{row_inline_len, EMPTY_ROW, META_ROW};
use crate::paged::{PagedArray, PagedMeta, Row};
use crate::store::{Checkpoint, Store};

/// Words of a row in each array: for a term of one posting (three words and the last word of
/// the row), of two, of up to five, and for every other term the row as it is.
const WIDTHS: [usize; 4] = [4, 8, 16, META_ROW];
const WHOLE: usize = 3;
/// In the word of a term: no row (the term has no postings).
const NONE: u32 = u32::MAX;
const ARRAY_SHIFT: u32 = 30;
const ROW_MASK: u32 = (1 << ARRAY_SHIFT) - 1;
/// Where the addresses of a term's blobs stand in a row that is not inline (the base run, the
/// delta run and the document frequencies; see `Postings::to_row`).
const BLOBS_AT: [usize; 3] = [0, 6, 11];

/// What a checkpoint records of rows kept by size.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SizedMeta {
    index: PagedMeta,
    arrays: [PagedMeta; 4],
    free: [Vec<u32>; 4],
}

pub struct Sized {
    /// Per term: the array (the two high bits) and the row in it, or `NONE`.
    index: PagedArray<u32>,
    arrays: [PagedArray<u32>; 4],
    /// The rows of each array that hold no term: a term whose postings no longer fit, or fit
    /// a narrower row, left them. A checkpoint records them, and the pages it wrote stay as
    /// they are whatever is done with these rows afterwards.
    free: [Vec<u32>; 4],
}

pub enum TermRows {
    /// One array of whole rows, as every space had before E14.
    Fixed(PagedArray<u32>),
    Sized(Box<Sized>),
}

/// A term's row for reading: `META_ROW` words.
pub enum TermRow<'a> {
    Page(Row<'a, u32>),
    Own([u32; META_ROW]),
}

impl Deref for TermRow<'_> {
    type Target = [u32];

    #[inline]
    fn deref(&self) -> &[u32] {
        match self {
            TermRow::Page(r) => r,
            TermRow::Own(r) => r,
        }
    }
}

/// The array a row belongs in: none for a term without postings.
#[inline]
fn array_of(row: &[u32]) -> Option<usize> {
    match row_inline_len(row) {
        Some(0) => None,
        Some(1) => Some(0),
        Some(2) => Some(1),
        Some(3..=5) => Some(2),
        _ => Some(WHOLE),
    }
}

impl Sized {
    fn new(store: &Arc<Store>, keep: bool) -> Self {
        Sized { index: PagedArray::new(store.clone(), 1, keep), arrays: WIDTHS.map(|w| PagedArray::new(store.clone(), w, keep)), free: Default::default() }
    }

    fn place(&self, t: usize) -> Result<Option<(usize, usize)>> {
        let e = self.index.row(t)?[0];
        Ok((e != NONE).then_some(((e >> ARRAY_SHIFT) as usize, (e & ROW_MASK) as usize)))
    }

    fn row(&self, t: usize) -> Result<TermRow<'_>> {
        let Some((a, i)) = self.place(t)? else {
            return Ok(TermRow::Own(EMPTY_ROW));
        };
        let r = self.arrays[a].row(i)?;
        if a == WHOLE {
            return Ok(TermRow::Page(r));
        }
        // the postings, and the last word of the row
        let w = WIDTHS[a];
        let mut out = [0u32; META_ROW];
        out[..w - 1].copy_from_slice(&r[..w - 1]);
        out[META_ROW - 1] = r[w - 1];
        Ok(TermRow::Own(out))
    }

    fn pack(row: &[u32], a: usize, out: &mut [u32]) {
        let w = WIDTHS[a];
        if a == WHOLE {
            out.copy_from_slice(row);
        } else {
            out[..w - 1].copy_from_slice(&row[..w - 1]);
            out[w - 1] = row[META_ROW - 1];
        }
    }

    fn update<R>(&mut self, t: usize, f: impl FnOnce(&mut [u32]) -> R) -> Result<R> {
        let old = self.place(t)?;
        let mut row = [0u32; META_ROW];
        row.copy_from_slice(&self.row(t)?);
        let out = f(&mut row);
        let new = array_of(&row);
        if let (Some((a, i)), Some(b)) = (old, new) {
            if a == b {
                Self::pack(&row, a, self.arrays[a].row_mut(i)?);
                return Ok(out);
            }
        }
        if let Some((a, i)) = old {
            if a == WHOLE {
                // so that nobody takes what the row held for the addresses of blobs
                self.arrays[a].row_mut(i)?.copy_from_slice(&EMPTY_ROW);
            }
            self.free[a].push(i as u32);
        }
        let e = match new {
            Some(b) => {
                let i = match self.free[b].pop() {
                    Some(i) => i as usize,
                    None => {
                        self.arrays[b].push(&EMPTY_ROW[..WIDTHS[b]])?;
                        self.arrays[b].rows() - 1
                    }
                };
                Self::pack(&row, b, self.arrays[b].row_mut(i)?);
                debug_assert!(i as u32 <= ROW_MASK);
                (b as u32) << ARRAY_SHIFT | i as u32
            }
            None => NONE,
        };
        self.index.row_mut(t)?[0] = e;
        Ok(out)
    }
}

impl TermRows {
    /// Rows by size, or (`sized` false) the one array of before E14.
    pub fn new(store: &Arc<Store>, keep: bool, sized: bool) -> Self {
        if sized {
            TermRows::Sized(Box::new(Sized::new(store, keep)))
        } else {
            TermRows::Fixed(PagedArray::new(store.clone(), META_ROW, keep))
        }
    }

    /// What a checkpoint recorded: `sized` if the space keeps its rows by size, `fixed`
    /// otherwise.
    pub fn restore(store: &Arc<Store>, fixed: &PagedMeta, sized: Option<&SizedMeta>, keep: bool) -> Self {
        match sized {
            Some(m) => {
                let mut i = 0;
                let arrays = WIDTHS.map(|_| {
                    i += 1;
                    PagedArray::restore(store.clone(), &m.arrays[i - 1], keep)
                });
                TermRows::Sized(Box::new(Sized { index: PagedArray::restore(store.clone(), &m.index, keep), arrays, free: m.free.clone() }))
            }
            None => TermRows::Fixed(PagedArray::restore(store.clone(), fixed, keep)),
        }
    }

    /// For the checkpoint's record: the one array (empty for rows kept by size) and the rows
    /// by size.
    pub fn meta(&self) -> (PagedMeta, Option<SizedMeta>) {
        match self {
            TermRows::Fixed(a) => (a.meta(), None),
            TermRows::Sized(s) => {
                let mut i = 0;
                let arrays = WIDTHS.map(|_| {
                    i += 1;
                    s.arrays[i - 1].meta()
                });
                (PagedMeta { rows: 0, row: META_ROW as u32, pages: Vec::new() }, Some(SizedMeta { index: s.index.meta(), arrays, free: s.free.clone() }))
            }
        }
    }

    /// Whether what a checkpoint recorded can be rows by size: every array with rows of its
    /// width.
    pub fn valid(m: &SizedMeta) -> bool {
        m.index.row == 1 && (0..WIDTHS.len()).all(|a| m.arrays[a].row as usize == WIDTHS[a] && m.free[a].iter().all(|&i| (i as u64) < m.arrays[a].rows))
    }

    /// Whether the rows are kept by size.
    pub fn sized(&self) -> bool {
        matches!(self, TermRows::Sized(_))
    }

    /// Bring the one array of before E14 to rows by size, within this checkpoint: every row
    /// as it is (also the ones changed since the last checkpoint), into the array for its
    /// size; the pages of the one array go back to the store. The blobs the rows name stay
    /// where they are. Under a memory budget (`keep` false) what is filled is written as it
    /// goes.
    pub fn to_sized(&mut self, cp: &mut Checkpoint<'_>, store: &Arc<Store>, keep: bool) -> Result<()> {
        let TermRows::Fixed(old) = self else { return Ok(()) };
        let mut new = Sized::new(store, keep);
        let per_page = old.rows_per_page();
        let mut packed = [0u32; META_ROW];
        for p in 0..old.pages() {
            let page = old.page_seq(p)?;
            for r in 0..per_page.min(old.rows() - p * per_page) {
                let row = &page[r * META_ROW..(r + 1) * META_ROW];
                let e = match array_of(row) {
                    Some(a) => {
                        let w = WIDTHS[a];
                        Sized::pack(row, a, &mut packed[..w]);
                        new.arrays[a].push(&packed[..w])?;
                        debug_assert!(new.arrays[a].rows() - 1 <= ROW_MASK as usize);
                        (a as u32) << ARRAY_SHIFT | (new.arrays[a].rows() - 1) as u32
                    }
                    None => NONE,
                };
                new.index.push(&[e])?;
            }
            drop(page);
            if !keep && p % 64 == 63 {
                // all but the page each array is filling
                new.index.flush_below(cp, new.index.pages().saturating_sub(1))?;
                for a in &mut new.arrays {
                    a.flush_below(cp, a.pages().saturating_sub(1))?;
                }
            }
        }
        old.release(cp);
        *self = TermRows::Sized(Box::new(new));
        Ok(())
    }

    /// Terms.
    pub fn rows(&self) -> usize {
        match self {
            TermRows::Fixed(a) => a.rows(),
            TermRows::Sized(s) => s.index.rows(),
        }
    }

    /// A new term, without postings.
    pub fn push_empty(&mut self) -> Result<()> {
        match self {
            TermRows::Fixed(a) => a.push(&EMPTY_ROW),
            TermRows::Sized(s) => s.index.push(&[NONE]),
        }
    }

    /// The row of term `t`.
    #[inline]
    pub fn row(&self, t: usize) -> Result<TermRow<'_>> {
        match self {
            TermRows::Fixed(a) => Ok(TermRow::Page(a.row(t)?)),
            TermRows::Sized(s) => s.row(t),
        }
    }

    /// Change the row of term `t` through `f`, which gets its `META_ROW` words.
    #[inline]
    pub fn update<R>(&mut self, t: usize, f: impl FnOnce(&mut [u32]) -> R) -> Result<R> {
        match self {
            TermRows::Fixed(a) => Ok(f(a.row_mut(t)?)),
            TermRows::Sized(s) => s.update(t, f),
        }
    }

    pub fn flush(&mut self, cp: &mut Checkpoint<'_>) -> Result<()> {
        match self {
            TermRows::Fixed(a) => a.flush(cp),
            TermRows::Sized(s) => {
                s.index.flush(cp)?;
                for a in &mut s.arrays {
                    a.flush(cp)?;
                }
                Ok(())
            }
        }
    }

    /// While compacting: the runs and document frequencies of the terms that lie at the end
    /// of the file are written lower down, and the rows say where. Returns how many moved.
    pub fn settle_blobs(&mut self, cp: &mut Checkpoint<'_>) -> Result<u64> {
        // a term of few postings has them in its row, where the addresses of the others are;
        // the narrow rows are all of that kind, and so are the unused whole ones
        let holds = |row: &[u32]| row_inline_len(row).is_none();
        match self {
            TermRows::Fixed(a) => a.settle_blobs(cp, &BLOBS_AT, holds),
            TermRows::Sized(s) => s.arrays[WHOLE].settle_blobs(cp, &BLOBS_AT, holds),
        }
    }

    /// Give every page back to the store: the space is being dropped.
    pub fn release(&mut self, cp: &mut Checkpoint<'_>) {
        match self {
            TermRows::Fixed(a) => a.release(cp),
            TermRows::Sized(s) => {
                s.index.release(cp);
                for a in &mut s.arrays {
                    a.release(cp);
                }
                s.free = Default::default();
            }
        }
    }

    /// Pages of the file the rows take.
    pub fn pages(&self) -> usize {
        match self {
            TermRows::Fixed(a) => a.pages(),
            TermRows::Sized(s) => s.index.pages() + s.arrays.iter().map(PagedArray::pages).sum::<usize>(),
        }
    }

    pub fn set_keep(&mut self, keep: bool) {
        match self {
            TermRows::Fixed(a) => a.set_keep(keep),
            TermRows::Sized(s) => {
                s.index.set_keep(keep);
                for a in &mut s.arrays {
                    a.set_keep(keep);
                }
            }
        }
    }

    pub fn resident_bytes(&self) -> usize {
        match self {
            TermRows::Fixed(a) => a.resident_bytes(),
            TermRows::Sized(s) => s.index.resident_bytes() + s.arrays.iter().map(PagedArray::resident_bytes).sum::<usize>() + s.free.iter().map(|f| f.len() * 4).sum::<usize>(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical::test_rows;
    use crate::store::io::SimIo;

    fn splitmix(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Rows of every kind written, changed to every other kind and read back, in both
    /// layouts, through checkpoints and reopening: the two give the same rows, and the rows
    /// by size take a third of the pages when most terms have a posting or two.
    #[test]
    fn rows_by_size_hold_what_the_one_array_holds() {
        for keep in [true, false] {
            let io = Arc::new(SimIo::new());
            let store = Arc::new(Store::create(io.clone(), 64).unwrap());
            let mut fixed = TermRows::new(&store, keep, false);
            let mut sized = TermRows::new(&store, keep, true);
            let mut model: Vec<[u32; META_ROW]> = Vec::new();
            let mut seed = 7u64;
            // one posting for most terms, as in a real collection
            let kind = |r: u64| match r % 16 {
                0..=7 => 1,
                8..=10 => 2 + (r >> 8) % 2,
                11..=12 => 4 + (r >> 8) % 5,
                13 => 0,
                _ => 9,
            };
            let mut pages = (0, 0);
            for round in 0..6 {
                for _ in 0..3000 {
                    fixed.push_empty().unwrap();
                    sized.push_empty().unwrap();
                    model.push(EMPTY_ROW);
                }
                for _ in 0..8000 {
                    let r = splitmix(&mut seed);
                    let t = (r >> 20) as usize % model.len();
                    let row = test_rows::row(kind(r) as usize, r as u32);
                    for rows in [&mut fixed, &mut sized] {
                        let was = rows.update(t, |w| {
                            let was: [u32; META_ROW] = w.try_into().unwrap();
                            w.copy_from_slice(&row);
                            was
                        });
                        assert_eq!(was.unwrap(), model[t], "term {t} before a change, round {round}");
                    }
                    model[t] = row;
                }
                let mut cp = store.checkpoint();
                fixed.flush(&mut cp).unwrap();
                sized.flush(&mut cp).unwrap();
                let (fm, _) = fixed.meta();
                let (_, sm) = sized.meta();
                let released = cp.finish(&[], round as u64).unwrap();
                store.release(released);
                assert!(TermRows::valid(sm.as_ref().unwrap()));
                // as a database that is opened again finds them
                fixed = TermRows::restore(&store, &fm, None, keep);
                sized = TermRows::restore(&store, &fm, sm.as_ref(), keep);
                assert_eq!((fixed.rows(), sized.rows()), (model.len(), model.len()));
                for (t, want) in model.iter().enumerate() {
                    assert_eq!(&fixed.row(t).unwrap()[..], &want[..], "term {t} in the one array, round {round}");
                    assert_eq!(&sized.row(t).unwrap()[..], &want[..], "term {t} by size, round {round}");
                }
                pages = (fixed.pages(), sized.pages());
            }
            assert!(pages.1 * 5 < pages.0 * 2, "{} pages by size, {} in one array", pages.1, pages.0);
            // the one array brought to rows by size, with changes no checkpoint has written:
            // the same rows, in about the pages the rows kept by size from the start take
            for _ in 0..500 {
                let r = splitmix(&mut seed);
                let t = (r >> 20) as usize % model.len();
                let row = test_rows::row(kind(r) as usize, r as u32);
                fixed.update(t, |w| w.copy_from_slice(&row)).unwrap();
                model[t] = row;
            }
            let used_before = store.stats().used_pages;
            let mut cp = store.checkpoint();
            fixed.to_sized(&mut cp, &store, keep).unwrap();
            assert!(fixed.sized());
            fixed.flush(&mut cp).unwrap();
            let (fm, sm) = fixed.meta();
            let released = cp.finish(&[], 100).unwrap();
            store.release(released);
            assert!(TermRows::valid(sm.as_ref().unwrap()) && fm.pages.is_empty());
            let converted = TermRows::restore(&store, &fm, sm.as_ref(), keep);
            assert_eq!(converted.rows(), model.len());
            for (t, want) in model.iter().enumerate() {
                assert_eq!(&converted.row(t).unwrap()[..], &want[..], "term {t} after the one array became rows by size");
            }
            assert!(converted.pages() <= pages.1 + 2 && converted.pages() * 5 < pages.0 * 2, "{} pages after, {} by size from the start", converted.pages(), pages.1);
            // the pages of the one array are free again
            assert!(store.stats().used_pages + (pages.0 - converted.pages()) as u32 <= used_before + 2, "{} pages in use before, {} after", used_before, store.stats().used_pages);
        }
    }
}

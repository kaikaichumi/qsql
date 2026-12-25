//! The changes to an ordered map that are not in its leaves: for a key, the row put there
//! (Some) or that the entry is gone (None). A table keeps one for what was committed since
//! its last checkpoint, a transaction one for what it has not committed.
//!
//! Most of what is put into one comes in the order of its keys: rows numbered as they are
//! inserted, a table loaded from a file that was sorted, a commit handing its rows on key by
//! key. Such entries are kept as they come, one behind the other (`Run`), and putting one
//! there costs a comparison with the last. The first entry that belongs between two others
//! turns the run into a tree, which it stays until it is emptied; a short run takes the
//! entry where it belongs instead. (It was a tree throughout: of the time of loading rows
//! into a table without an index, a fifth went into the two trees a row passes through.)

use std::cmp::Ordering;
use std::collections::btree_map;
use std::collections::BTreeMap;
use std::ops::Bound;

type Entry = (Vec<u8>, Option<Vec<u8>>);

/// A run up to this long takes an entry in its middle and stays a run.
const SHORT: usize = 32;

/// A run from this long on is searched from where the key is likely to be (`likely`).
const LONG: usize = 64;

/// Where in a run the entry of `key` is likely to be: as far along as the eight bytes after
/// what the first and the last key share are between theirs. For keys that are the numbers of
/// rows in the order they were given, that is the place itself or one beside it. None for a
/// key that does not begin as those two do (it is before the run, after it, or the place
/// says nothing).
fn likely(run: &[Entry], key: &[u8]) -> Option<usize> {
    let (first, last) = (run.first()?.0.as_slice(), run.last()?.0.as_slice());
    let shared = first.iter().zip(last).take_while(|(a, b)| a == b).count();
    if key.len() < shared || key[..shared] != first[..shared] {
        return None;
    }
    let head = |k: &[u8]| {
        let mut bytes = [0u8; 8];
        let rest = &k[shared..];
        let n = rest.len().min(8);
        bytes[..n].copy_from_slice(&rest[..n]);
        u64::from_be_bytes(bytes)
    };
    let (a, b) = (head(first), head(last));
    if b <= a {
        return None;
    }
    let along = (head(key).clamp(a, b) - a) as u128;
    Some((along * (run.len() - 1) as u128 / (b - a) as u128) as usize)
}

/// The first place in a run whose key is not below `key`; with `after`, the first whose key
/// is above it. A long run is looked at where the key is likely to be first, then twice as
/// far from there with every step until the place lies between two that were looked at:
/// a search of the whole run from its middle reads a key in another part of memory at every
/// step, which made reading rows that were loaded and not yet checkpointed half as slow
/// again as it was in a tree.
fn bound(run: &[Entry], key: &[u8], after: bool) -> usize {
    let below = |e: &Entry| if after { e.0.as_slice() <= key } else { e.0.as_slice() < key };
    let (mut lo, mut hi) = (0, run.len());
    if let Some(guess) = likely(run, key).filter(|_| run.len() >= LONG) {
        let mut step = 1;
        if below(&run[guess]) {
            lo = guess + 1;
            while lo < hi {
                let at = (lo + step - 1).min(hi - 1);
                if below(&run[at]) {
                    lo = at + 1;
                    step *= 2;
                } else {
                    hi = at;
                    break;
                }
            }
        } else {
            hi = guess;
            while lo < hi {
                let at = hi.saturating_sub(step).max(lo);
                if below(&run[at]) {
                    lo = at + 1;
                    break;
                }
                hi = at;
                step *= 2;
            }
        }
    }
    lo + run[lo..hi].partition_point(below)
}

pub(crate) struct Delta(Kind);

enum Kind {
    /// In key order.
    Run(Vec<Entry>),
    Tree(BTreeMap<Vec<u8>, Option<Vec<u8>>>),
}

impl Default for Delta {
    fn default() -> Self {
        Delta::new()
    }
}

impl Delta {
    pub const fn new() -> Self {
        Delta(Kind::Run(Vec::new()))
    }

    pub fn len(&self) -> usize {
        match &self.0 {
            Kind::Run(r) => r.len(),
            Kind::Tree(t) => t.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        *self = Delta::new();
    }

    /// Where `key` is in the run, or where it belongs.
    fn place(run: &[Entry], key: &[u8]) -> Result<usize, usize> {
        match run.last() {
            None => Err(0),
            Some((last, _)) if last.as_slice() < key => Err(run.len()),
            _ => {
                let at = bound(run, key, false);
                if run.get(at).is_some_and(|(k, _)| k.as_slice() == key) {
                    Ok(at)
                } else {
                    Err(at)
                }
            }
        }
    }

    pub fn get(&self, key: &[u8]) -> Option<&Option<Vec<u8>>> {
        match &self.0 {
            Kind::Run(r) => Self::place(r, key).ok().map(|i| &r[i].1),
            Kind::Tree(t) => t.get(key),
        }
    }

    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.get(key).is_some()
    }

    /// Put `value` under `key`; what was there.
    pub fn insert(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) -> Option<Option<Vec<u8>>> {
        let run = match &mut self.0 {
            Kind::Tree(t) => return t.insert(key, value),
            Kind::Run(r) => r,
        };
        match Self::place(run, &key) {
            Ok(i) => Some(std::mem::replace(&mut run[i].1, value)),
            Err(i) if i == run.len() => {
                run.push((key, value));
                None
            }
            Err(i) if run.len() < SHORT => {
                run.insert(i, (key, value));
                None
            }
            Err(_) => {
                let mut tree: BTreeMap<_, _> = std::mem::take(run).into_iter().collect();
                tree.insert(key, value);
                self.0 = Kind::Tree(tree);
                None
            }
        }
    }

    /// Whether an entry under `key` would be the last one: a key after every other.
    pub fn comes_last(&self, key: &[u8]) -> bool {
        self.last_key().is_none_or(|last| last < key)
    }

    /// Put an entry whose key comes after every other. One whose key does not comes back,
    /// and nothing was done.
    pub fn append(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) -> Result<(), Entry> {
        if !self.comes_last(&key) {
            return Err((key, value));
        }
        match &mut self.0 {
            Kind::Run(r) => r.push((key, value)),
            Kind::Tree(t) => {
                t.insert(key, value);
            }
        }
        Ok(())
    }

    /// Take the entry of `key` out; what it was.
    pub fn remove(&mut self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        match &mut self.0 {
            Kind::Tree(t) => t.remove(key),
            Kind::Run(r) => match Self::place(r, key) {
                Ok(i) if i + 1 == r.len() => r.pop().map(|e| e.1),
                Ok(i) => Some(r.remove(i).1),
                Err(_) => None,
            },
        }
    }

    /// Take every entry of `other`; one of a key that is here already replaces the one here.
    /// Both are gone through once, where putting the entries one after the other looks for
    /// the place of each: for many entries at a time (the index entries of a transaction).
    /// Two runs make a run, anything else a tree.
    pub fn absorb(&mut self, other: Delta) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other;
            return;
        }
        let tree = |k: Kind| match k {
            Kind::Tree(t) => t,
            Kind::Run(r) => r.into_iter().collect(),
        };
        self.0 = match (std::mem::take(self).0, other.0) {
            (Kind::Run(mut a), Kind::Run(b)) => {
                if a.last().zip(b.first()).is_some_and(|(last, first)| last.0 < first.0) {
                    a.extend(b);
                    Kind::Run(a)
                } else {
                    let mut out = Vec::with_capacity(a.len() + b.len());
                    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
                    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
                        match x.0.cmp(&y.0) {
                            Ordering::Less => out.extend(a.next()),
                            Ordering::Greater => out.extend(b.next()),
                            Ordering::Equal => {
                                a.next();
                                out.extend(b.next());
                            }
                        }
                    }
                    out.extend(a);
                    out.extend(b);
                    Kind::Run(out)
                }
            }
            (a, b) => {
                let (mut a, mut b) = (tree(a), tree(b));
                a.append(&mut b);
                Kind::Tree(a)
            }
        };
    }

    /// Take the entry with the last key out.
    pub fn pop_last(&mut self) -> Option<Entry> {
        match &mut self.0 {
            Kind::Run(r) => r.pop(),
            Kind::Tree(t) => t.pop_last(),
        }
    }

    /// The last key.
    pub fn last_key(&self) -> Option<&[u8]> {
        match &self.0 {
            Kind::Run(r) => r.last().map(|(k, _)| k.as_slice()),
            Kind::Tree(t) => t.last_key_value().map(|(k, _)| k.as_slice()),
        }
    }

    /// The entries of a key range, in key order (and from either end). The range has to be
    /// one: a lower bound that is not above the upper one, and not both excluding one key.
    pub fn range(&self, (lo, hi): (Bound<&[u8]>, Bound<&[u8]>)) -> Range<'_> {
        match &self.0 {
            Kind::Tree(t) => Range::Tree(t.range::<[u8], _>((lo, hi))),
            Kind::Run(r) => {
                let from = match lo {
                    Bound::Unbounded => 0,
                    Bound::Included(k) => bound(r, k, false),
                    Bound::Excluded(k) => bound(r, k, true),
                };
                let to = match hi {
                    Bound::Unbounded => r.len(),
                    Bound::Included(k) => bound(r, k, true),
                    Bound::Excluded(k) => bound(r, k, false),
                };
                Range::Run(r[from..to.max(from)].iter())
            }
        }
    }

    pub fn iter(&self) -> Range<'_> {
        self.range((Bound::Unbounded, Bound::Unbounded))
    }

    #[cfg(test)]
    pub fn keys(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.iter().map(|(k, _)| k)
    }

    #[cfg(test)]
    fn is_run(&self) -> bool {
        matches!(self.0, Kind::Run(_))
    }
}

pub(crate) enum Range<'a> {
    Run(std::slice::Iter<'a, Entry>),
    Tree(btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>),
}

impl<'a> Iterator for Range<'a> {
    type Item = (&'a Vec<u8>, &'a Option<Vec<u8>>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Range::Run(r) => r.next().map(|(k, v)| (k, v)),
            Range::Tree(t) => t.next(),
        }
    }
}

impl DoubleEndedIterator for Range<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Range::Run(r) => r.next_back().map(|(k, v)| (k, v)),
            Range::Tree(t) => t.next_back(),
        }
    }
}

pub(crate) enum IntoIter {
    Run(std::vec::IntoIter<Entry>),
    Tree(btree_map::IntoIter<Vec<u8>, Option<Vec<u8>>>),
}

impl Iterator for IntoIter {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        match self {
            IntoIter::Run(r) => r.next(),
            IntoIter::Tree(t) => t.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            IntoIter::Run(r) => r.size_hint(),
            IntoIter::Tree(t) => t.size_hint(),
        }
    }
}

/// The entries in key order.
impl IntoIterator for Delta {
    type Item = Entry;
    type IntoIter = IntoIter;

    fn into_iter(self) -> IntoIter {
        match self.0 {
            Kind::Run(r) => IntoIter::Run(r.into_iter()),
            Kind::Tree(t) => IntoIter::Tree(t.into_iter()),
        }
    }
}

impl FromIterator<Entry> for Delta {
    fn from_iter<I: IntoIterator<Item = Entry>>(entries: I) -> Self {
        let mut d = Delta::new();
        for (k, v) in entries {
            d.insert(k, v);
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rand(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    fn key(n: u64) -> Vec<u8> {
        format!("k{n:07}").into_bytes()
    }

    fn same(d: &Delta, model: &BTreeMap<Vec<u8>, Option<Vec<u8>>>, x: &mut u64, space: u64) {
        assert_eq!(d.len(), model.len());
        assert_eq!(d.is_empty(), model.is_empty());
        assert!(d.iter().eq(model.iter()), "every entry, in order");
        assert!(d.iter().rev().eq(model.iter().rev()), "every entry, from the last down");
        assert_eq!(d.last_key(), model.keys().next_back().map(Vec::as_slice));
        for _ in 0..12 {
            let k = key(rand(x) % (space + 3));
            assert_eq!(d.get(&k), model.get(&k));
            assert_eq!(d.contains_key(&k), model.contains_key(&k));
            assert_eq!(d.comes_last(&k), model.keys().next_back().is_none_or(|last| *last < k));
            let (a, b) = (key(rand(x) % (space + 3)), key(rand(x) % (space + 3)));
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            let bounds: [(Bound<&[u8]>, Bound<&[u8]>); 7] = [
                (Bound::Included(&a), Bound::Included(&b)),
                (Bound::Included(&a), Bound::Excluded(&b)),
                (Bound::Excluded(&a), Bound::Included(&b)),
                (Bound::Excluded(&a), Bound::Excluded(&b)),
                (Bound::Unbounded, Bound::Included(&b)),
                (Bound::Excluded(&a), Bound::Unbounded),
                (Bound::Unbounded, Bound::Unbounded),
            ];
            for range in bounds {
                // (a tree refuses a range that excludes one key from both sides)
                if matches!(range, (Bound::Excluded(_), Bound::Excluded(_))) && a == b {
                    continue;
                }
                assert!(d.range(range).eq(model.range::<[u8], _>(range)));
                assert!(d.range(range).rev().eq(model.range::<[u8], _>(range).rev()));
            }
        }
    }

    /// Every way of use, beside a tree that is given the same: keys that come in order, keys
    /// that do not (from the first entry on, late in a long run, in a short one), entries
    /// replaced and taken out again as a statement that is taken back does.
    #[test]
    fn a_delta_is_what_a_tree_of_the_same_entries_is() {
        for (seed, shape) in [(1u64, 0u64), (2, 1), (3, 2), (4, 3), (5, 4), (6, 5)] {
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed);
            let (mut d, mut model) = (Delta::new(), BTreeMap::new());
            let mut next = 0u64;
            let mut undo: Vec<(Vec<u8>, Option<Option<Vec<u8>>>)> = Vec::new();
            for step in 0..3000u64 {
                let r = rand(&mut x);
                // how often a key is not the next one, by the shape of the run
                let out_of_order = match shape {
                    0 => false,
                    1 => r % 2 == 0,
                    2 => step > 2500 && r % 4 == 0,
                    3 => step < 20 && r % 3 == 0,
                    4 => r % 50 == 0,
                    _ => step == 1700,
                };
                let k = if out_of_order && next > 0 {
                    // (a key that is there, or one between two that are; for the single one of
                    // shape 5 the latter)
                    key(r % next * 2 + if shape == 5 { 1 } else { (r >> 20) % 2 })
                } else {
                    next += 1;
                    key(next * 2)
                };
                let v = match (r >> 30) % 5 {
                    0 => None,
                    n => Some(vec![n as u8; (r >> 40) as usize % 9]),
                };
                let comes_last = d.comes_last(&k);
                // (either way of putting it)
                let was = match if r % 3 == 0 { d.append(k.clone(), v.clone()) } else { Err((k.clone(), v.clone())) } {
                    Ok(()) => None,
                    Err((k, v)) => d.insert(k, v),
                };
                assert_eq!(was, model.insert(k.clone(), v));
                assert!(!comes_last || was.is_none());
                undo.push((k, was));
                if step % 97 == 96 {
                    same(&d, &model, &mut x, next * 2);
                }
                // a statement that is taken back: its changes, the last one first
                if step % 211 == 210 {
                    for (k, was) in undo.drain(..).rev().take((r >> 50) as usize % 40) {
                        match was {
                            Some(v) => assert_eq!(d.insert(k.clone(), v.clone()), model.insert(k, v)),
                            None => {
                                // (the last entry of all is taken out without its key)
                                if d.last_key() == Some(k.as_slice()) && r % 2 == 0 {
                                    assert_eq!(d.pop_last(), model.pop_last());
                                } else {
                                    assert_eq!(d.remove(&k), model.remove(&k));
                                }
                            }
                        }
                    }
                    same(&d, &model, &mut x, next * 2);
                }
                if undo.len() > 64 {
                    undo.drain(..undo.len() - 64);
                }
            }
            same(&d, &model, &mut x, next * 2);
            assert_eq!(d.is_run(), shape == 0 || shape == 3, "shape {shape}: only keys in order, or the others while it was short, leave it a run");
            assert_eq!(d.remove(b"not there"), None);
            let collected: Delta = model.clone().into_iter().collect();
            assert!(collected.is_run() && collected.iter().eq(model.iter()), "entries that come sorted are a run");
            assert!(d.into_iter().eq(model.into_iter()));
        }
        // a long run is searched from where a key is likely to be: keys that are numbers in
        // a row, numbers with gaps, crowded at one end, texts that share a beginning, keys of
        // different lengths, and one key many times as long as the others
        for shape in 0..7u64 {
            let mut x = 0x2545_F491_4F6C_DD1Du64.wrapping_mul(shape + 3);
            let mut keys: Vec<Vec<u8>> = (0..2500u64)
                .map(|i| match shape {
                    0 => [&[3u8][..], &(i ^ (1 << 63)).to_be_bytes()].concat(),
                    1 => [&[3u8][..], &((i * i * 37) ^ (1 << 63)).to_be_bytes()].concat(),
                    2 => [&[3u8][..], &(if i < 2400 { i } else { i << 40 }).to_be_bytes(), &[7u8][..]].concat(),
                    3 => format!("user_{:09}", i * 3).into_bytes(),
                    4 => format!("{}", rand(&mut x) % 100_000).into_bytes(),
                    5 => vec![b'a'; (i % 40) as usize + 1].into_iter().chain((i / 40).to_be_bytes()).collect(),
                    _ => [&(rand(&mut x) % 50).to_be_bytes()[..], &vec![9u8; (rand(&mut x) % 3) as usize * 300][..]].concat(),
                })
                .collect();
            keys.sort();
            keys.dedup();
            let model: BTreeMap<Vec<u8>, Option<Vec<u8>>> = keys.iter().map(|k| (k.clone(), Some(vec![k.len() as u8]))).collect();
            let d: Delta = model.clone().into_iter().collect();
            assert!(d.is_run(), "shape {shape}");
            let mut asked: Vec<Vec<u8>> = keys.iter().step_by(7).cloned().collect();
            for k in keys.iter().step_by(5) {
                // keys beside the ones there: a byte more, a byte less, the last byte changed
                asked.push([&k[..], &[0u8][..]].concat());
                asked.push(k[..k.len() - 1].to_vec());
                let mut other = k.clone();
                *other.last_mut().unwrap() ^= 1;
                asked.push(other);
            }
            asked.extend([Vec::new(), vec![0], vec![0xFF; 12]]);
            for k in &asked {
                assert_eq!(d.get(k), model.get(k), "shape {shape}: {k:?}");
                assert!(d.range((Bound::Included(k.as_slice()), Bound::Unbounded)).take(3).eq(model.range::<[u8], _>((Bound::Included(k.as_slice()), Bound::Unbounded)).take(3)), "shape {shape}: from {k:?}");
                assert!(d.range((Bound::Excluded(k.as_slice()), Bound::Unbounded)).take(3).eq(model.range::<[u8], _>((Bound::Excluded(k.as_slice()), Bound::Unbounded)).take(3)), "shape {shape}: after {k:?}");
                assert!(d.range((Bound::Unbounded, Bound::Included(k.as_slice()))).rev().take(3).eq(model.range::<[u8], _>((Bound::Unbounded, Bound::Included(k.as_slice()))).rev().take(3)), "shape {shape}: up to {k:?}");
                assert!(d.range((Bound::Unbounded, Bound::Excluded(k.as_slice()))).rev().take(3).eq(model.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(k.as_slice()))).rev().take(3)), "shape {shape}: below {k:?}");
            }
        }
        // one taking the entries of another, in every pairing of run and tree, with keys
        // that both hold, keys of one only, and one whose keys all come after the other's
        for seed in 0..60u64 {
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 11);
            let mut make = |n: u64, from: u64, sorted: bool| -> (Delta, BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
                let (mut d, mut model) = (Delta::new(), BTreeMap::new());
                for i in 0..n {
                    let r = rand(&mut x);
                    let k = key(from + if sorted { i * 3 } else { r % (n * 3 + 1) });
                    let v = (r >> 33) % 4 != 0;
                    let v = v.then(|| vec![seed as u8; (r >> 40) as usize % 5]);
                    d.insert(k.clone(), v.clone());
                    model.insert(k, v);
                }
                (d, model)
            };
            let n = [0, 1, 7, 40, 300][seed as usize % 5];
            let m = [0, 1, 9, 50, 200][(seed / 5) as usize % 5];
            let (mut a, mut model) = make(n, 0, seed % 2 == 0);
            let (b, other) = make(m, if seed % 7 == 0 { 5000 } else { seed % 3 }, seed % 4 < 2);
            let runs = a.is_run() && b.is_run();
            a.absorb(b);
            model.extend(other);
            assert!(a.iter().eq(model.iter()), "seed {seed}");
            assert_eq!(a.len(), model.len());
            assert!(a.is_run() == runs || n == 0 || m == 0, "seed {seed}: two runs make a run, anything else a tree");
            same(&a, &model, &mut x, 6000);
        }
        let mut d = Delta::new();
        d.insert(b"a".to_vec(), None);
        d.clear();
        assert!(d.is_empty() && d.get(b"a").is_none() && d.pop_last().is_none() && d.last_key().is_none());
    }
}

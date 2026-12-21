//! The joins of a block. The rows of the first FROM item go through the others one at a
//! time: each stage puts the values of its partners into the row's own places and hands it
//! on, and the last one gives it to whoever asked (a grouping, a projection, a list). No
//! step in between is kept, and whoever has enough rows ends all of it.
//!
//! A stage finds the partners of a row by a key of its table while the rows are few, and
//! otherwise among all rows of its item, hashed by the equalities that link it. Which of the
//! two, it knows only after some rows: those it has not decided about wait (`Stage::held`),
//! unless the rows asked for are few (`eager`).
//!
//! The rows leave in the order they come: by the first item, then the second, and so on
//! (the rows of the right side of a RIGHT or FULL JOIN that found no partner at the end).

use super::keys::{KeyRef, Keys};
use super::*;

/// Takes the rows of a join; false when it has enough.
pub(super) type Sink<'f> = &'f mut dyn FnMut(&mut Row) -> Result<bool>;

/// Up to so many rows are looked up by a key one by one, whatever the size of the table.
const FEW: usize = 16;
/// And up to one for so many rows of the table, depending on whether the table lies in memory
/// or may have to be read from the file, where a lookup reads a page for a row.
const NEAR: u64 = 2;
const FAR: u64 = 8;
/// What is kept of an item whose rows a key could find too, where the budget is small.
const KEPT: u64 = 32 << 20;

/// No row: the end of a chain in `Partners`.
const END: u32 = u32::MAX;

/// A FROM item to be joined to the rows of those before it.
pub(super) struct Stage<'p> {
    /// Its number among the block's items, and what is known of it.
    item: usize,
    src: &'p PSource,
    /// The conditions the item decides alone, checked as it is read.
    pushed: Vec<&'p Conj>,
    /// Those that link it to the items before it. Of an inner join they are among `after`
    /// too; of an outer join they say whether two rows are partners.
    link: Vec<&'p Conj>,
    /// The WHERE conditions that can be decided once this item is there.
    after: Vec<&'p Conj>,
    /// The key of its table that finds the partners of one row.
    path: Option<(&'p Arc<TableDef>, Path<'p>)>,
    /// So many rows are looked up by it; when there are more, the item is read once.
    few: usize,
    looked: usize,
    /// The table, and the bounds of the key looked for.
    reader: Option<Reader<'p>>,
    lo: Vec<u8>,
    hi: Vec<u8>,
    held: Vec<Row>,
    all: Option<All<'p>>,
    /// What EXPLAIN says of how the item was read.
    notes: Vec<String>,
}

/// All rows of an item, to find partners in.
struct All<'p> {
    rows: Vec<Row>,
    /// The equalities that link the item: the side of the rows before it, its own.
    pairs: Vec<(&'p B, &'p B)>,
    /// The keys there are (None: there is no equality, every row is tried), the first row of
    /// each, and for a row the next one with the same key.
    keys: Option<Keys>,
    first: Vec<u32>,
    next: Vec<u32>,
    /// What a row is looked up by, where that is not just a column of it.
    made: Vec<HKey>,
    /// Rows that looked for partners, and (RIGHT, FULL) the rows that were one.
    probing: u64,
    partnered: Vec<bool>,
}

/// What `key_prefix` made.
enum Prefix {
    /// A primary key.
    Whole,
    /// What keys begin with.
    Part,
    /// Nothing is equal to a value of it.
    Nothing,
    /// It is not one beginning.
    Other,
}

impl<'p> Stage<'p> {
    fn inner(&self) -> bool {
        self.src.join == Join::Inner
    }

    /// Whether the rows before it stay when they have no partner.
    fn keeps_left(&self) -> bool {
        matches!(self.src.join, Join::Left | Join::Full)
    }

    /// Whether its own rows stay when they have no partner.
    pub fn keeps_right(&self) -> bool {
        matches!(self.src.join, Join::Right | Join::Full)
    }

    /// Where its values stand in the block's row.
    fn places(&self) -> std::ops::Range<usize> {
        self.src.off..self.src.off + self.src.width
    }

    /// The rows before it come anew.
    pub fn restart(&mut self) {
        self.held.clear();
        self.looked = 0;
        if let Some(all) = &mut self.all {
            all.probing = 0;
            all.partnered.fill(false);
        }
    }
}

impl<'a> Ctx<'a> {
    /// The stages that join the items `order` to rows that hold those in `joined`. Each of
    /// `conjs` not `applied` yet is decided as soon as the items it reads are there. `coming`:
    /// so many rows come for certain, where that is known.
    pub(super) fn stages<'p>(&self, s: &'p PSelect, order: &[usize], mut joined: u64, conjs: &[usize], applied: &mut [bool], coming: Option<u64>) -> Vec<Stage<'p>> {
        let mut stages = Vec::with_capacity(order.len());
        for &j in order {
            let src = &s.sources[j];
            let bit = 1u64 << j;
            let (mut pushed, mut link): (Vec<&Conj>, Vec<&Conj>) = (Vec::new(), Vec::new());
            if src.join == Join::Inner {
                for &ci in conjs {
                    let c = &s.conj[ci];
                    if applied[ci] || c.wait & !(joined | bit) != 0 {
                        continue;
                    }
                    if c.mask == bit {
                        pushed.push(c);
                        applied[ci] = true;
                    } else if c.mask & bit != 0 && c.mask & !(joined | bit) == 0 {
                        link.push(c);
                    }
                }
            } else {
                for c in &src.on {
                    // (a row that fails a condition of its own has no partner, and may stay for that)
                    if c.mask == bit && !matches!(src.join, Join::Right | Join::Full) {
                        pushed.push(c);
                    } else {
                        link.push(c);
                    }
                }
            }
            let (mut path, mut few) = (None, 0);
            if let (PKind::Table(def), Join::Inner | Join::Left) = (&src.kind, src.join) {
                let candidates: Vec<&Conj> = pushed.iter().chain(&link).copied().collect();
                path = find_path(self, def, src, j, &candidates, joined, None).map(|p| (def, p));
                few = match &path {
                    // (what it finds is the same for every row)
                    Some((_, p)) if !p.reads_row() => 1,
                    // (nothing to wait for)
                    _ if stages.is_empty() && coming.is_some_and(|n| n > self.few(def) as u64) => 0,
                    _ => self.few(def),
                };
            }
            joined |= bit;
            let mut after = Vec::new();
            for &ci in conjs {
                let c = &s.conj[ci];
                if !applied[ci] && (c.mask | c.wait) & !joined == 0 {
                    applied[ci] = true;
                    after.push(c);
                }
            }
            stages.push(Stage { item: j, src, pushed, link, after, path, few, looked: 0, reader: None, lo: Vec::new(), hi: Vec::new(), held: Vec::new(), all: None, notes: Vec::new() });
        }
        stages
    }

    /// So many rows are looked up in a table by a key; for more it is read once.
    pub(super) fn few(&self, def: &TableDef) -> usize {
        let near = self.budget().is_none_or(|b| self.view().bytes(def.id, None) < b / 4);
        FEW.max((self.view().rows(def.id) / if near { NEAR } else { FAR }) as usize)
    }

    /// The database's memory budget.
    fn budget(&self) -> Option<u64> {
        self.host.and_then(|(db, ..)| db.memory_budget()).map(|b| b as u64)
    }

    /// Whether the row passes every condition.
    fn passes(&self, conds: &[&Conj], row: &[Value], env: &Env) -> Result<bool> {
        let e = Env { row, up: Some(env) };
        for c in conds {
            if !self.is_true(&c.e, &e)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A row that holds the values up to the first of `stages` goes through them. The places
    /// of their items are NULL in it, and are again when this returns.
    pub(super) fn push(&self, stages: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        let Some((st, rest)) = stages.split_first_mut() else { return sink(row) };
        if let PKind::Func(f, args) = &st.src.kind {
            return self.call_for(st, *f, args, rest, row, env, eager, sink);
        }
        if st.all.is_none() {
            if st.path.is_some() && st.looked + st.held.len() < st.few {
                // (`usize::MAX`: every row is looked up, there is nothing to wait for)
                if !eager && st.few != usize::MAX {
                    st.held.push(row.clone());
                    return Ok(true);
                }
                return self.look_up(st, rest, row, env, eager, sink);
            }
            let all = self.read_all(st, row.len(), env)?;
            for mut waited in std::mem::take(&mut st.held) {
                if !(if all { self.match_all(st, rest, &mut waited, env, eager, sink) } else { self.look_up(st, rest, &mut waited, env, eager, sink) })? {
                    return Ok(false);
                }
            }
            if !all {
                return self.look_up(st, rest, row, env, eager, sink);
            }
        }
        self.match_all(st, rest, row, env, eager, sink)
    }

    /// The row with the values of a stage in it goes on.
    #[allow(clippy::too_many_arguments)]
    fn go_on(&self, after: &[&Conj], rest: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        if !after.is_empty() && !self.passes(after, row, env)? {
            return Ok(true);
        }
        self.push(rest, row, env, eager, sink)
    }

    /// No more rows come: those that waited go through, then those of a right side that
    /// found no partner. `row` has no values.
    pub(super) fn finish(&self, stages: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        let Some((st, rest)) = stages.split_first_mut() else { return Ok(true) };
        for mut waited in std::mem::take(&mut st.held) {
            if !self.look_up(st, rest, &mut waited, env, eager, sink)? {
                return Ok(false);
            }
        }
        if st.keeps_right() {
            if st.all.is_none() {
                self.read_all(st, row.len(), env)?;
            }
            let places = st.places();
            let all = st.all.as_mut().expect("read above");
            for (own, partnered) in all.rows.iter_mut().zip(&all.partnered) {
                if *partnered {
                    continue;
                }
                super::super::row_read()?;
                row[places.clone()].swap_with_slice(own);
                let go = self.go_on(&st.after, rest, row, env, eager, sink);
                row[places.clone()].swap_with_slice(own);
                if !go? {
                    return Ok(false);
                }
            }
        }
        self.finish(rest, row, env, eager, sink)
    }

    /// Say how the stages found their rows (EXPLAIN).
    pub(super) fn tell(&self, stages: &mut [Stage<'_>]) {
        if self.steps.borrow().is_none() {
            return;
        }
        for st in stages {
            let name = &st.src.name;
            if let (Some((def, path)), true) = (&st.path, st.looked > 0 || st.all.is_none()) {
                self.note(|| format!("{name}: join by {} for {} row(s)", path_name(def, path), st.looked));
            }
            for n in st.notes.drain(..) {
                self.note(|| n);
            }
            match &st.all {
                Some(all) if all.keys.is_none() => self.note(|| format!("{name}: nested loop, {} x {} rows", all.probing, all.rows.len())),
                Some(all) => self.note(|| format!("{name}: hash join on {} key(s), {} row(s) hashed, {} probing", all.pairs.len(), all.rows.len(), all.probing)),
                None if matches!(st.src.kind, PKind::Func(..)) => self.note(|| format!("{name}: called for {} row(s)", st.looked)),
                None if st.path.is_none() => self.note(|| format!("{name}: not read, no row is there to join it to")),
                None => {}
            }
        }
    }

    /// The partners of a row by the stage's key.
    fn look_up(&self, st: &mut Stage<'_>, rest: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        st.looked += 1;
        let places = st.places();
        let (inner, keeps_left) = (st.inner(), st.keeps_left());
        let Stage { src, pushed, link, after, path, reader, lo, hi, .. } = st;
        let Some((def, path)) = path else { return Ok(true) };
        let reader = reader.get_or_insert_with(|| Reader::new(def, src, path.index));
        let (mut matched, mut enough) = (false, false);
        let mut partner = |local: &mut Row, row: &mut Row| {
            row[places.clone()].swap_with_slice(local);
            // (what links an inner join is among `after`)
            let go = (|| {
                if !self.passes(pushed, row, env)? || (!inner && !self.passes(link, row, env)?) {
                    return Ok(true);
                }
                matched = true;
                self.go_on(after, rest, row, env, eager, &mut *sink)
            })();
            row[places.clone()].swap_with_slice(local);
            enough = !*go.as_ref().unwrap_or(&true);
            go
        };
        match self.key_prefix(def, path, &Env { row, up: Some(env) }, lo)? {
            // one row, or none
            Prefix::Whole => {
                if self.read_one(reader, lo)? {
                    let mut local = std::mem::take(&mut reader.buf);
                    let go = partner(&mut local, row);
                    reader.buf = local;
                    go?;
                }
            }
            Prefix::Part => {
                hi.clone_from(lo);
                hi.push(K_END);
                self.read(reader, Bound::Included(lo), Bound::Excluded(hi), false, &mut 0, &mut |_, local| partner(local, row))?;
            }
            Prefix::Nothing => {}
            Prefix::Other => {
                let ranges = self.resolve(def, path, &Env { row, up: Some(env) })?;
                self.table_rows(def, src, path.index, ranges.as_deref(), &mut |local| partner(local, row))?;
            }
        }
        if enough {
            return Ok(false);
        }
        if keeps_left && !matched {
            return self.go_on(&st.after, rest, row, env, eager, sink);
        }
        Ok(true)
    }

    /// The key a path looks for, when it is one key or all that begin with it.
    fn key_prefix(&self, def: &TableDef, path: &Path<'_>, env: &Env, key: &mut Vec<u8>) -> Result<Prefix> {
        key.clear();
        if !matches!(path.tail, Tail::None) {
            return Ok(Prefix::Other);
        }
        for (i, (b, nulls)) in path.eq.iter().enumerate() {
            match key_at(self.eval(b, env)?, def.key_type(path.cols[i])) {
                KeyAt::Null if *nulls => key.push(K_NULL),
                KeyAt::At(v) => encode_key_as(&v, def.key_as(path.cols[i]), key)?,
                KeyAt::Unknown => return Ok(Prefix::Other),
                _ => return Ok(Prefix::Nothing),
            }
        }
        let all = path.index.is_none() && path.eq.len() == if def.pk.is_empty() { 1 } else { def.pk.len() };
        Ok(if all { Prefix::Whole } else { Prefix::Part })
    }

    /// The partners of a row among all rows of the stage's item.
    fn match_all(&self, st: &mut Stage<'_>, rest: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        let places = st.places();
        let (inner, keeps_left, keeps_right) = (st.inner(), st.keeps_left(), st.keeps_right());
        let Some(all) = &mut st.all else { return Ok(true) };
        all.probing += 1;
        let mut at = match &all.keys {
            None if all.rows.is_empty() => END,
            None => 0,
            Some(keys) => {
                for (made, (b, _)) in all.made.iter_mut().zip(&all.pairs) {
                    if !matches!(b, B::Col(0, _)) {
                        *made = self.hkey(b, &Env { row, up: Some(env) })?.unwrap_or(HKey::Null);
                    }
                }
                let key = |i: usize| match all.pairs[i].0 {
                    B::Col(0, c) => KeyRef::of(&row[*c]),
                    _ => KeyRef::made(&all.made[i]),
                };
                if (0..all.pairs.len()).any(|i| key(i).is_null()) {
                    END
                } else {
                    keys.find(key).map_or(END, |n| all.first[n as usize])
                }
            }
        };
        let mut matched = false;
        while at != END {
            super::super::row_read()?;
            let i = at as usize;
            at = all.next[i];
            row[places.clone()].swap_with_slice(&mut all.rows[i]);
            let go = (|| {
                if !inner && !self.passes(&st.link, row, env)? {
                    return Ok(true);
                }
                matched = true;
                if keeps_right {
                    all.partnered[i] = true;
                }
                self.go_on(&st.after, rest, row, env, eager, sink)
            })();
            row[places.clone()].swap_with_slice(&mut all.rows[i]);
            if !go? {
                return Ok(false);
            }
        }
        if keeps_left && !matched {
            return self.go_on(&st.after, rest, row, env, eager, sink);
        }
        Ok(true)
    }

    /// The rows a function in FROM gives for a row: its arguments may read the items before it.
    #[allow(clippy::too_many_arguments)]
    fn call_for(&self, st: &mut Stage<'_>, f: TableFunc, args: &[B], rest: &mut [Stage<'_>], row: &mut Row, env: &Env, eager: bool, sink: Sink<'_>) -> Result<bool> {
        if st.keeps_right() {
            return Err(err(format!("{}(...) cannot stand on the right of a RIGHT or FULL JOIN", st.src.name)));
        }
        st.looked += 1;
        let places = st.places();
        let inner = st.inner();
        let vals: Vec<Value> = args.iter().map(|a| self.eval(a, &Env { row, up: Some(env) })).collect::<Result<_>>()?;
        let (mut matched, mut enough) = (false, false);
        f.run(self, &vals, &mut |local| {
            super::super::row_read()?;
            row[places.clone()].iter_mut().zip(local).for_each(|(slot, v)| *slot = v);
            if !self.passes(&st.pushed, row, env)? || (!inner && !self.passes(&st.link, row, env)?) {
                return Ok(true);
            }
            matched = true;
            enough = !self.go_on(&st.after, rest, row, env, eager, sink)?;
            Ok(!enough)
        })?;
        row[places].fill(Value::Null);
        if enough {
            return Ok(false);
        }
        if st.keeps_left() && !matched {
            return self.go_on(&st.after, rest, row, env, eager, sink);
        }
        Ok(true)
    }

    /// Read the rows of a stage's item that pass its own conditions, and hash them by the
    /// equalities that link it to the items before it. False where they are more than is to be
    /// kept in memory and a key finds them too: then every row is looked up.
    fn read_all(&self, st: &mut Stage<'_>, width: usize, env: &Env) -> Result<bool> {
        let told = self.steps.borrow().as_ref().map(Vec::len);
        let places = st.places();
        // a row of the block with this item's values alone
        let mut own = vec![Value::Null; width];
        let mut rows: Vec<Row> = Vec::new();
        // (a path whose values are the same for every row says nothing the hash does not)
        let mut left = match (&st.path, self.budget()) {
            (Some((_, p)), Some(b)) if p.reads_row() => (b / 4).max(KEPT) as i64,
            _ => i64::MAX,
        };
        let fits = self.item_rows(st.item, st.src, &st.pushed, env, &mut own, &mut |own| {
            let row: Row = own[places.clone()].iter_mut().map(|v| std::mem::replace(v, Value::Null)).collect();
            left -= weight(&row);
            rows.push(row);
            Ok(left > 0)
        })?;
        if !fits {
            if let (Some(at), Some(steps)) = (told, self.steps.borrow_mut().as_mut()) {
                steps.truncate(at);
                steps.push(format!("{}: its rows are too many to be kept in memory beside each other", st.src.name));
            }
            st.few = usize::MAX;
            return Ok(false);
        }
        if rows.len() >= END as usize {
            return Err(err(format!("{}: more than {END} rows to join", st.src.name)));
        }
        let bit = 1u64 << st.item;
        let (mut pairs, mut paired): (Vec<(&B, &B)>, Vec<&Conj>) = (Vec::new(), Vec::new());
        for c in &st.link {
            if let Some((l, r, ml, mr)) = c.equality() {
                if ml & bit == 0 && mr == bit {
                    pairs.push((l, r));
                } else if mr & bit == 0 && ml == bit {
                    pairs.push((r, l));
                } else {
                    continue;
                }
                paired.push(c);
            }
        }
        let mut next = vec![END; rows.len()];
        let (mut keys, mut first) = (None, Vec::new());
        let mut made = vec![HKey::Null; pairs.len()];
        if pairs.is_empty() {
            (0..rows.len().saturating_sub(1)).for_each(|i| next[i] = i as u32 + 1);
        } else {
            let mut all = Keys::new(pairs.len(), rows.len());
            // whether equal keys are all the equalities ask for
            let mut plain = true;
            // (from the last row to the first: a chain then has them in the order they were read)
            for i in (0..rows.len()).rev() {
                for (made, (_, b)) in made.iter_mut().zip(&pairs) {
                    if !matches!(b, B::Col(0, _)) {
                        own[places.clone()].swap_with_slice(&mut rows[i]);
                        let k = self.hkey(b, &Env { row: &own, up: Some(env) });
                        own[places.clone()].swap_with_slice(&mut rows[i]);
                        *made = k?.unwrap_or(HKey::Null);
                    }
                }
                let key = |j: usize| match pairs[j].1 {
                    B::Col(0, c) => KeyRef::of(&rows[i][*c - places.start]),
                    _ => KeyRef::made(&made[j]),
                };
                if (0..pairs.len()).any(|j| key(j).is_null()) {
                    continue;
                }
                plain &= (0..pairs.len()).all(|j| key(j).plain());
                let n = all.number(key) as usize;
                if n == first.len() {
                    first.push(END);
                }
                next[i] = std::mem::replace(&mut first[n], i as u32);
            }
            if plain {
                let apart = |c: &&Conj| !paired.iter().any(|p| std::ptr::eq(*p, *c));
                st.after.retain(apart);
                st.link.retain(apart);
            }
            keys = Some(all);
        }
        let partnered = vec![false; if st.keeps_right() { rows.len() } else { 0 }];
        if let (Some(at), Some(steps)) = (told, self.steps.borrow_mut().as_mut()) {
            st.notes.extend(steps.split_off(at));
        }
        st.all = Some(All { rows, pairs, keys, first, next, made, probing: 0, partnered });
        Ok(true)
    }

    /// Call `f` with the rows of an item that pass its own conditions, each in its places of
    /// `row` (where `f` may take the values out; the rest of it is left alone), until it
    /// returns false.
    #[allow(clippy::too_many_arguments)]
    fn item_rows(&self, item: usize, src: &PSource, pushed: &[&Conj], env: &Env, row: &mut Row, f: Sink<'_>) -> Result<bool> {
        let places = src.off..src.off + src.width;
        let mut enough = false;
        let mut one = |row: &mut Row| -> Result<bool> {
            enough = self.passes(pushed, row, env)? && !f(row)?;
            Ok(!enough)
        };
        match &src.kind {
            PKind::Table(def) => {
                let path = find_path(self, def, src, item, pushed, 0, None);
                let ranges = match &path {
                    Some(p) => self.resolve(def, p, &Env { row, up: Some(env) })?,
                    None => None,
                };
                self.note(|| match (&path, &ranges) {
                    (Some(p), Some(_)) => format!("{}: read by {}", src.name, path_name(def, p)),
                    _ => format!("{}: full scan ({} rows)", src.name, self.view().rows(def.id)),
                });
                self.table_rows(def, src, path.as_ref().and_then(|p| p.index), ranges.as_deref(), &mut |local| {
                    row[places.clone()].swap_with_slice(local);
                    let go = one(row);
                    row[places.clone()].swap_with_slice(local);
                    go
                })?;
            }
            PKind::Sub(p) => {
                let mut read = 0;
                self.stream(p, env, &mut |local| {
                    read += 1;
                    super::super::row_read()?;
                    row[places.clone()].clone_from_slice(local);
                    one(row)
                })?;
                self.note(|| format!("{}: subquery ({read} rows)", src.name));
            }
            PKind::Step(id) => {
                let rows = self.steps_of.borrow().get(id).cloned().unwrap_or_default();
                for local in rows.iter() {
                    super::super::row_read()?;
                    row[places.clone()].clone_from_slice(local);
                    if !one(row)? {
                        break;
                    }
                }
            }
            PKind::Func(..) => return Err(err(format!("{}(...) reads no rows of its own", src.name))),
            PKind::Retrieve => return Err(err("retrieve(...) must be the first item in FROM")),
        }
        row[places].fill(Value::Null);
        Ok(!enough)
    }

    /// The block's FROM and WHERE, its items in the order `order`: `sink` gets full-width
    /// rows that pass every conjunct. `k` is the number of rows a retrieval is asked for,
    /// `eager` that the rows wanted are few.
    pub(super) fn join(&self, s: &PSelect, order: &[usize], env: &Env, k: Option<usize>, eager: bool, sink: Sink<'_>) -> Result<()> {
        let mut applied = vec![false; s.conj.len()];
        let all: Vec<usize> = (0..s.conj.len()).collect();
        if let Some(r) = &s.retrieve {
            let rows = self.retrieve_rows(s, r, env, k.unwrap_or(10), &mut applied)?;
            return self.join_rows(s, &order[1..], rows, 1, &all, &mut applied, env, eager, sink);
        }
        self.join_rows(s, order, vec![vec![Value::Null; s.width]], 0, &all, &mut applied, env, eager, sink)
    }

    /// Join the FROM items `order` to `rows`, which hold the items in `joined` (none: one row
    /// without values).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn join_rows(&self, s: &PSelect, order: &[usize], rows: Vec<Row>, joined: u64, conjs: &[usize], applied: &mut [bool], env: &Env, eager: bool, sink: Sink<'_>) -> Result<()> {
        let mut at_once = Vec::new();
        for &ci in conjs {
            let c = &s.conj[ci];
            if !applied[ci] && (c.mask | c.wait) & !joined == 0 {
                applied[ci] = true;
                at_once.push(c);
            }
        }
        let mut stages = self.stages(s, order, joined, conjs, applied, None);
        // the first item is read row by row where there is nothing to join it to
        let lead = joined == 0 && stages.first().is_some_and(|st| st.inner() && !matches!(st.src.kind, PKind::Func(..)));
        let mut go = true;
        for mut row in rows {
            if !self.passes(&at_once, &row, env)? {
                continue;
            }
            go = if lead {
                let (st, rest) = stages.split_first_mut().expect("there is a first item");
                self.item_rows(st.item, st.src, &st.pushed, env, &mut row, &mut |row| self.go_on(&st.after, rest, row, env, eager, sink))?
            } else {
                self.push(&mut stages, &mut row, env, eager, sink)?
            };
            if !go {
                break;
            }
        }
        let stages = &mut stages[lead as usize..];
        if go {
            self.finish(stages, &mut vec![Value::Null; s.width], env, eager, sink)?;
        }
        self.tell(stages);
        Ok(())
    }
}

/// About what a row takes in memory, with its place in the hash.
fn weight(row: &Row) -> i64 {
    let of = |v: &Value| match v {
        Value::Text(t) => t.len() + 16,
        Value::Blob(b) => b.len() + 16,
        Value::Vector(v) => v.len() * 4 + 16,
        Value::Json(_) => 256,
        _ => 0,
    };
    (96 + row.iter().map(|v| std::mem::size_of::<Value>() + of(v)).sum::<usize>()) as i64
}

//! Which FROM item a block reads first, and in what order the others are joined to it. The
//! answer is the same whatever the order (the rows may come in another one); what it costs
//! is not: `FROM orders o JOIN customers c ON c.id = o.customer_id WHERE c.name = 'Bo'` reads
//! one customer and their orders by an index, or every order there is.
//!
//! There are no statistics of the tables. How many rows a key and its constants name is
//! counted, up to a point, and the rest guessed; so the items stay in the order they are
//! written in unless another one looks much better.

use super::*;

/// What things cost, in rows read by a scan: a row looked up by a key, a row hashed and kept,
/// a row looked up in the hash.
const LOOK: f64 = 5.0;
const HASH: f64 = 2.5;
const PROBE: f64 = 0.5;
/// How many entries of a key are counted at most.
const COUNTED: usize = 512;
/// A first item with no more rows than these is as good as any.
const FINE: f64 = 64.0;
/// Another order has to cost less than this share of the written one's.
const BETTER: f64 = 0.6;
/// Up to so many items are put in order.
const ITEMS: usize = 16;
/// Guessed: what is left by a condition that is an equality, and by another one.
const EQUAL: f64 = 0.1;
const OTHER: f64 = 0.4;

/// What is known of an item before anything is joined to it.
struct Alone {
    /// Rows of its table, and those that pass its own conditions.
    total: f64,
    rows: f64,
    /// What reading them costs.
    cost: f64,
    /// The share of the rows that pass the conditions.
    share: f64,
}

impl<'a> Ctx<'a> {
    /// The order to join the block's items in, as indexes into its sources. `fetch`: so many
    /// rows are wanted, the first in the block's ORDER BY if it has one.
    pub(super) fn item_order(&self, s: &PSelect, env: &Env, fetch: Option<usize>) -> Result<Vec<usize>> {
        let written: Vec<usize> = (0..s.sources.len()).collect();
        // items behind an outer join or a function that reads those before it stay there
        let free = s.sources.iter().take_while(|src| src.join == Join::Inner && matches!(src.kind, PKind::Table(_) | PKind::Sub(_) | PKind::Step(_))).count();
        if free < 2 || free > ITEMS || s.retrieve.is_some() {
            return Ok(written);
        }
        let blank = vec![Value::Null; s.width];
        let inside = Env { row: &blank, up: Some(env) };
        let first = self.alone(s, 0, &inside)?;
        if first.rows <= FINE {
            return Ok(written);
        }
        let mut items = vec![first];
        for j in 1..free {
            items.push(self.alone(s, j, &inside)?);
        }
        let wanted = fetch.filter(|_| s.group.is_none() && s.wins.is_empty() && !s.distinct).map(|n| n as f64);
        let mut fans: Vec<Option<f64>> = vec![None; free];
        // the cost of the items in the order they are written, then of the best one found for
        // each item that may be first
        let as_written = self.cost(s, &items, 0, Some(&written[..free]), wanted, &mut fans)?.0;
        let mut best: Option<(f64, Vec<usize>)> = None;
        for start in 0..free {
            let (cost, order) = self.cost(s, &items, start, None, wanted, &mut fans)?;
            if best.as_ref().is_none_or(|(c, _)| cost < *c) {
                best = Some((cost, order));
            }
        }
        Ok(match best {
            Some((cost, mut order)) if cost < as_written * BETTER => {
                order.extend(free..s.sources.len());
                order
            }
            _ => written,
        })
    }

    /// What an item gives by itself. `inside`: a row of the block without values.
    fn alone(&self, s: &PSelect, j: usize, inside: &Env) -> Result<Alone> {
        let src = &s.sources[j];
        let bit = 1u64 << j;
        let own: Vec<&Conj> = s.conj.iter().filter(|c| c.mask == bit && c.wait == 0).collect();
        let def = match &src.kind {
            PKind::Table(def) => def,
            PKind::Step(id) => {
                let n = self.steps_of.borrow().get(id).map_or(0, |r| r.len()) as f64;
                return Ok(Alone { total: n, rows: n * passing(&own), cost: n, share: passing(&own) });
            }
            // (a subquery runs once whatever the order; how many rows it has is not known)
            PKind::Sub(p) => {
                let n = self.results.borrow().get(&p.id).map_or(1000, |r| r.len()) as f64;
                return Ok(Alone { total: n, rows: n * passing(&own), cost: n, share: passing(&own) });
            }
            _ => return Ok(Alone { total: 1000.0, rows: 1000.0, cost: 1000.0, share: 1.0 }),
        };
        let total = self.view().rows(def.id) as f64;
        if let Some(path) = find_path(self, def, src, j, &own, 0, None) {
            if unique(def, &path) {
                return Ok(Alone { total, rows: 1.0, cost: LOOK, share: 1.0 / total.max(1.0) });
            }
            if let Some(ranges) = self.resolve(def, &path, inside)? {
                let n = self.count(def, path.index, &ranges)?;
                let rows = if n >= COUNTED { (total / 4.0).max(COUNTED as f64) } else { n as f64 };
                let rest = own.len().saturating_sub(path.eq.len() + !matches!(path.tail, Tail::None) as usize);
                let rows = rows * OTHER.powi(rest as i32);
                let look = if path.index.is_some() { LOOK } else { 1.0 };
                return Ok(Alone { total, rows, cost: rows * look + 1.0, share: rows / total.max(1.0) });
            }
        }
        let share = passing(&own);
        Ok(Alone { total, rows: total * share, cost: total, share })
    }

    /// The entries of a key in the ranges, up to `COUNTED`.
    fn count(&self, def: &TableDef, index: Option<&IndexDef>, ranges: &[(Vec<u8>, Vec<u8>)]) -> Result<usize> {
        let mut n = 0;
        for (lo, hi) in ranges {
            let (lo, hi) = (Bound::Included(lo.as_slice()), Bound::Excluded(hi.as_slice()));
            match index {
                Some(ix) => self.view().index_scan_dir(def.id, ix.id, lo, hi, false, &mut |_| {
                    n += 1;
                    Ok(n < COUNTED)
                })?,
                None => self.view().scan_dir(def.id, lo, hi, false, &mut |_, _| {
                    n += 1;
                    Ok(n < COUNTED)
                })?,
            }
            if n >= COUNTED {
                break;
            }
        }
        Ok(n)
    }

    /// About how many rows of a table have one value in the first `eq` columns of a key, from
    /// its first entries.
    fn fan(&self, def: &TableDef, index: Option<&IndexDef>, eq: usize) -> Result<f64> {
        let (mut n, mut values, mut last) = (0usize, 0usize, Vec::new());
        if eq == 0 {
            return Ok((self.view().rows(def.id) as f64 * OTHER).max(1.0));
        }
        let mut entry = |k: &[u8]| {
            let prefix = &k[..key_prefix_len(k, eq)];
            if n == 0 || prefix != last.as_slice() {
                last = prefix.to_vec();
                values += 1;
            }
            n += 1;
            Ok(n < COUNTED)
        };
        match index {
            Some(ix) => self.view().index_scan_dir(def.id, ix.id, Bound::Unbounded, Bound::Unbounded, false, &mut entry)?,
            None => self.view().scan_dir(def.id, Bound::Unbounded, Bound::Unbounded, false, &mut |k, _| entry(k))?,
        }
        Ok((n as f64 / values.max(1) as f64).max(1.0))
    }

    /// What joining the items costs from `start` on, in the order given, or taking the
    /// cheapest one next each time; and that order.
    fn cost(&self, s: &PSelect, items: &[Alone], start: usize, given: Option<&[usize]>, wanted: Option<f64>, fans: &mut [Option<f64>]) -> Result<(f64, Vec<usize>)> {
        let mut order = vec![start];
        let mut joined = 1u64 << start;
        let first = &items[start];
        let (mut cost, mut rows) = (first.cost, first.rows);
        if let Some(n) = wanted {
            if s.order.is_empty() || self.leads_order(s, start) {
                // it ends when there are enough rows: after the `n` first ones, or as many
                // more as the conditions on all items drop of them
                let passing: f64 = items.iter().enumerate().filter(|(j, _)| *j != start).map(|(_, i)| i.share).product();
                let needed = (n / (passing * first.share).max(1e-9)).min(first.total);
                if needed * LOOK < cost {
                    (cost, rows) = (needed * LOOK, needed);
                }
            }
        }
        for k in 1..items.len() {
            let mut next: Option<(f64, f64, usize)> = None;
            for j in 0..items.len() {
                if joined & (1 << j) != 0 || given.is_some_and(|g| g[k] != j) {
                    continue;
                }
                let (c, r) = self.joining(s, items, j, joined, rows, fans)?;
                // the fewest rows go on, at the least cost
                if next.is_none_or(|(nc, nr, _)| c + r < nc + nr) {
                    next = Some((c, r, j));
                }
            }
            let Some((c, r, j)) = next else { break };
            cost += c;
            rows = r;
            joined |= 1 << j;
            order.push(j);
        }
        Ok((cost, order))
    }

    /// Joining item `j` to `rows` rows that hold the items in `joined`: the cost, and the rows
    /// there are then.
    fn joining(&self, s: &PSelect, items: &[Alone], j: usize, joined: u64, rows: f64, fans: &mut [Option<f64>]) -> Result<(f64, f64)> {
        let src = &s.sources[j];
        let bit = 1u64 << j;
        let item = &items[j];
        let usable: Vec<&Conj> = s.conj.iter().filter(|c| c.mask & bit != 0 && (c.mask | c.wait) & !(joined | bit) == 0).collect();
        let linked = usable.iter().any(|c| c.mask != bit && c.equality().is_some());
        // what is hashed has one partner for each row, or so
        let hashed = (item.cost + item.rows * HASH + rows * PROBE, if linked { rows * item.share.max(1.0 / item.total.max(1.0)) } else { rows * item.rows });
        if let PKind::Table(def) = &src.kind {
            if let Some(path) = find_path(self, def, src, j, &usable, joined, None) {
                let uses_link = path.reads_row();
                let fan = if unique(def, &path) {
                    1.0
                } else if uses_link {
                    match fans[j] {
                        Some(f) => f,
                        None => *fans[j].insert(self.fan(def, path.index, path.eq.len())?),
                    }
                } else {
                    item.rows
                };
                let out = rows * fan * if uses_link { item.share } else { 1.0 };
                let few = if uses_link { self.few(def) as f64 } else { 1.0 };
                return Ok(if rows <= few { (rows * LOOK * fan.max(1.0), out) } else { (hashed.0, out) });
            }
        }
        Ok(if linked { hashed } else { (item.cost + rows * item.rows, hashed.1) })
    }

    /// Whether a key of an item's table has its rows in the order the block asks for, as far as
    /// the first ORDER BY key goes.
    fn leads_order(&self, s: &PSelect, j: usize) -> bool {
        let src = &s.sources[j];
        let (PKind::Table(def), Some(o)) = (&src.kind, s.order.first()) else { return false };
        let b = match &o.key {
            OrderKey::Out(i) => &s.items[*i],
            OrderKey::Expr(b) => b,
        };
        let B::Col(0, c) = b else { return false };
        let Some(col) = c.checked_sub(src.off).filter(|c| *c < src.width) else { return false };
        let pk = def.pk.first().map_or(def.columns.len(), |&c| c as usize);
        col == pk || def.indexes.iter().any(|ix| ix.columns.first() == Some(&(col as u32)))
    }
}

/// The share of rows that pass conditions of which nothing else is known.
fn passing(conds: &[&Conj]) -> f64 {
    conds.iter().map(|c| if c.equality().is_some() { EQUAL } else { OTHER }).product()
}

/// Whether a path finds one row at most.
fn unique(def: &TableDef, p: &Path<'_>) -> bool {
    let cols = p.index.map_or(if def.pk.is_empty() { 1 } else { def.pk.len() }, |ix| ix.columns.len());
    p.eq.len() == cols && p.index.is_none_or(|ix| ix.unique)
}

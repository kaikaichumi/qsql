//! What the conditions of a block say of its joins, once all of them are bound.
//!
//! `a LEFT JOIN b ON ... WHERE b.x = 1` keeps no row of `a` without a partner: the missing
//! row of `b` has no `x`. Such a join is an inner one, and its tables can then be read in any
//! order and by any condition. The same holds for the sides of a RIGHT and a FULL JOIN.
//!
//! And `a.x = b.y AND b.y = 5` says that `a.x` is 5, which may be what an index is made of.

use super::*;

/// Make of every outer join the plainest one that gives the same rows, then say what each
/// condition has to wait for.
pub(super) fn settle(b: &mut Block) {
    for k in (1..b.sources.len()).rev() {
        let join = b.sources[k].join;
        if join == Join::Inner {
            continue;
        }
        // The items whose missing rows do not come through: by the conditions that are
        // decided behind this join, and by those that say which rows are partners in a later
        // RIGHT JOIN (a row before it that has none is dropped).
        let mut gone = b.conj.iter().filter(|c| c.home >= k).fold(0, |m, c| m | refuses(&c.e, &b.sources));
        for (j, src) in b.sources.iter().enumerate().skip(k + 1).filter(|(_, src)| src.join == Join::Right) {
            gone |= src.on.iter().fold(0, |m, c| m | refuses(&c.e, &b.sources)) & ((1 << j) - 1);
        }
        let own = gone & (1 << k) != 0;
        let before = gone & ((1 << k) - 1) != 0;
        let plainer = match join {
            Join::Left if own => Join::Inner,
            Join::Right if before => Join::Inner,
            Join::Full if own && before => Join::Inner,
            // rows before it without a partner are gone, its own stay
            Join::Full if own => Join::Right,
            Join::Full if before => Join::Left,
            _ => join,
        };
        b.sources[k].join = plainer;
        if plainer == Join::Inner {
            let on = std::mem::take(&mut b.sources[k].on);
            b.conj.extend(on);
        }
    }
    constants(b);
    for c in &mut b.conj {
        // (the rows a RIGHT or FULL JOIN adds come when it is done)
        c.wait = (1..=c.home).rev().find(|&j| matches!(b.sources.get(j).map(|s| s.join), Some(Join::Right | Join::Full))).map_or(0, |j| 1 << j);
    }
}

/// `x = y` and `y = 5`: `x = 5` too, where both columns compare with a value alike.
fn constants(b: &mut Block) {
    let same_kind = |x: usize, y: usize| {
        let kind = |c: usize| {
            let src = &b.sources[source_of(&b.sources, c)?];
            let PKind::Table(def) = &src.kind else { return None };
            match def.columns.get(c - src.off) {
                Some(col) => Some(col.ty),
                // the number of the row
                None => Some(Type::Int),
            }
        };
        kind(x).is_some_and(|k| matches!(k, Type::Int | Type::Text) && kind(y) == Some(k))
    };
    let column = |x: &B| if let B::Col(0, c) = x { Some(*c) } else { None };
    let (mut links, mut known) = (Vec::new(), Vec::new());
    for c in &b.conj {
        let Some((l, r, ml, mr)) = c.equality() else { continue };
        match (column(l), column(r)) {
            (Some(x), Some(y)) if ml != mr && same_kind(x, y) => links.push((x, y, c.home)),
            (Some(x), None) if mr == 0 && constant(r) => known.push((x, c.e.clone(), c.home)),
            (None, Some(x)) if ml == 0 && constant(l) => known.push((x, c.e.clone(), c.home)),
            _ => {}
        }
    }
    let told = known.len();
    let mut at = 0;
    while at < known.len() {
        let (x, e, home) = known[at].clone();
        at += 1;
        for &(l, r, link) in &links {
            let y = if l == x {
                r
            } else if r == x {
                l
            } else {
                continue;
            };
            if known.iter().any(|(c, ..)| *c == y) {
                continue;
            }
            let mut e = e.clone();
            e.replace(&|part| if matches!(part, B::Col(0, c) if *c == x) { Some(B::Col(0, y)) } else { None });
            known.push((y, e, home.max(link)));
        }
    }
    for (_, e, home) in known.drain(told..) {
        let mut c = conj_of(e, &b.sources);
        c.home = home;
        b.conj.push(c);
    }
}

/// A value that is there before any row is read.
fn constant(b: &B) -> bool {
    match b {
        B::Lit(v) => !v.is_null(),
        B::Param(..) => true,
        B::Col(up, _) => *up > 0,
        B::Conv(x, _) => constant(x),
        _ => false,
    }
}

/// The items of which a missing row makes a condition not true.
fn refuses(b: &B, sources: &[PSource]) -> u64 {
    let refuses = |x: &B| refuses(x, sources);
    let null = |x: &B| nulls(x, sources);
    match b {
        B::Bin(Op::And, l, r) => refuses(l) | refuses(r),
        B::Bin(Op::Or, l, r) => refuses(l) & refuses(r),
        B::Not(x) => null(x),
        // IS NOT NULL
        B::IsNull(x, true) => null(x),
        B::Is(l, r, false, _) => match (&**l, &**r) {
            (x, B::Lit(v)) | (B::Lit(v), x) if !v.is_null() => null(x),
            _ => 0,
        },
        B::InSub(xs, _, false, _) => xs.iter().fold(0, |m, x| m | null(x)),
        B::InList(x, _, false, _) => null(x),
        b => null(b),
    }
}

/// The items of which a missing row makes the value NULL.
fn nulls(b: &B, sources: &[PSource]) -> u64 {
    let null = |x: &B| nulls(x, sources);
    match b {
        B::Col(0, c) => source_of(sources, *c).map_or(0, |j| 1 << j),
        B::Neg(x) | B::Not(x) | B::Fold(x) | B::Key(x, _) | B::Conv(x, _) | B::Cast(x, _) => null(x),
        // (0 AND NULL is 0, 1 OR NULL is 1)
        B::Bin(Op::And | Op::Or, l, r) => null(l) & null(r),
        B::Bin(_, l, r) | B::Loose(_, l, r) | B::Collated(_, l, r, ..) => null(l) | null(r),
        B::Like(l) => null(&l.text) | null(&l.pattern),
        B::InList(x, list, _, _) if !list.is_empty() => null(x),
        B::Func(Func::Lower | Func::Upper | Func::Length | Func::Substr | Func::Trim | Func::Ltrim | Func::Rtrim | Func::Abs | Func::Round | Func::Same, args) => args.first().map_or(0, null),
        _ => 0,
    }
}

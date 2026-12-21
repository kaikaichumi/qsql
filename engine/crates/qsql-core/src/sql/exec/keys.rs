//! Numbers for the different keys of rows, in the order they first come: the groups of a
//! GROUP BY, the rows of a join that can be partners. A key is made of one value or several;
//! looking one up copies nothing (a `HashMap` would want a key of its own to look with).

use std::hash::{BuildHasher, Hasher};

use crate::hash::Seeded;
use crate::value::{HKey, Value};

/// No key: the end of a chain.
const END: u32 = u32::MAX;

/// A value as a key, where it lies.
pub(super) enum KeyRef<'v> {
    Int(i64),
    Text(&'v str),
    Key(&'v HKey),
    Made(HKey),
}

impl<'v> KeyRef<'v> {
    pub fn of(v: &'v Value) -> KeyRef<'v> {
        match v {
            Value::Int(i) => KeyRef::Int(*i),
            Value::Text(t) => KeyRef::Text(t),
            v => match HKey::of(v) {
                HKey::Int(i) => KeyRef::Int(i),
                k => KeyRef::Made(k),
            },
        }
    }

    /// The same of a key that was made already.
    pub fn made(k: &'v HKey) -> KeyRef<'v> {
        match k {
            HKey::Int(i) => KeyRef::Int(*i),
            HKey::Text(t) => KeyRef::Text(t),
            k => KeyRef::Key(k),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, KeyRef::Key(HKey::Null) | KeyRef::Made(HKey::Null))
    }

    /// Whether two values that are this key are equal in every comparison.
    pub fn plain(&self) -> bool {
        match self {
            KeyRef::Int(_) | KeyRef::Text(_) => true,
            KeyRef::Key(k) => matches!(k, HKey::Float(_)),
            KeyRef::Made(k) => matches!(k, HKey::Float(_)),
        }
    }

    fn hash(&self, h: &mut impl Hasher) {
        match self {
            KeyRef::Int(i) => h.write_u64(*i as u64),
            KeyRef::Text(t) => h.write(t.as_bytes()),
            KeyRef::Key(k) => std::hash::Hash::hash(k, h),
            KeyRef::Made(k) => std::hash::Hash::hash(k, h),
        }
    }

    fn is(&self, key: &HKey) -> bool {
        match (self, key) {
            (KeyRef::Int(a), HKey::Int(b)) => a == b,
            (KeyRef::Text(a), HKey::Text(b)) => a == b,
            (KeyRef::Int(_) | KeyRef::Text(_), _) => false,
            (KeyRef::Key(a), b) => *a == b,
            (KeyRef::Made(a), b) => a == b,
        }
    }

    fn owned(self) -> HKey {
        match self {
            KeyRef::Int(i) => HKey::Int(i),
            KeyRef::Text(t) => HKey::Text(t.to_string()),
            KeyRef::Key(k) => k.clone(),
            KeyRef::Made(k) => k,
        }
    }
}

pub(super) struct Keys {
    /// Values in a key.
    arity: usize,
    /// The values of the keys, one key after the other.
    values: Vec<HKey>,
    /// For a hash the last key with it, and before each key the one before it.
    heads: Vec<u32>,
    next: Vec<u32>,
    hashes: Vec<u64>,
}

impl Keys {
    /// For keys of `arity` values, about so many of them.
    pub fn new(arity: usize, expected: usize) -> Keys {
        Keys { arity, values: Vec::new(), heads: vec![END; expected.clamp(8, 1 << 28).next_power_of_two()], next: Vec::new(), hashes: Vec::new() }
    }

    /// The number of a key if it is there; `key(i)` is its `i`th value.
    #[inline]
    pub fn find<'v>(&self, key: impl Fn(usize) -> KeyRef<'v>) -> Option<u32> {
        if self.arity == 1 {
            // (made once: it may take work)
            let k = key(0);
            return self.look(self.hash(std::iter::once(&k)), |_, have| k.is(have));
        }
        let hash = {
            let mut h = Seeded.build_hasher();
            (0..self.arity).for_each(|i| key(i).hash(&mut h));
            h.finish()
        };
        self.look(hash, |i, have| key(i).is(have))
    }

    /// The number of a key, a new one if it was not there.
    pub fn number<'v>(&mut self, key: impl Fn(usize) -> KeyRef<'v>) -> u32 {
        if let Some(n) = self.find(&key) {
            return n;
        }
        let hash = {
            let mut h = Seeded.build_hasher();
            (0..self.arity).for_each(|i| key(i).hash(&mut h));
            h.finish()
        };
        if self.next.len() >= self.heads.len() {
            self.grow();
        }
        let n = self.next.len() as u32;
        self.values.extend((0..self.arity).map(|i| key(i).owned()));
        self.hashes.push(hash);
        let head = hash as usize & (self.heads.len() - 1);
        self.next.push(self.heads[head]);
        self.heads[head] = n;
        n
    }

    fn hash<'k, 'v: 'k>(&self, values: impl Iterator<Item = &'k KeyRef<'v>>) -> u64 {
        let mut h = Seeded.build_hasher();
        values.for_each(|v| v.hash(&mut h));
        h.finish()
    }

    #[inline]
    fn look(&self, hash: u64, is: impl Fn(usize, &HKey) -> bool) -> Option<u32> {
        let mut at = self.heads[hash as usize & (self.heads.len() - 1)];
        while at != END {
            let i = at as usize;
            if self.values[i * self.arity..(i + 1) * self.arity].iter().enumerate().all(|(j, have)| is(j, have)) {
                return Some(at);
            }
            at = self.next[i];
        }
        None
    }

    fn grow(&mut self) {
        let size = self.heads.len() * 4;
        self.heads.clear();
        self.heads.resize(size, END);
        for (i, hash) in self.hashes.iter().enumerate() {
            let head = *hash as usize & (size - 1);
            self.next[i] = std::mem::replace(&mut self.heads[head], i as u32);
        }
    }
}

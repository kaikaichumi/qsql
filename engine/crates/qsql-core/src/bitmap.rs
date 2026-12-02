//! Dense bitmaps with one bit per chunk slot. A query's eligibility (alive, ACL, filter) is one
//! of these, so combining conditions is word-wise and counting matches is a popcount.

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Bitmap {
    words: Vec<u64>,
    len: usize,
}

impl Bitmap {
    pub fn new(len: usize) -> Self {
        Bitmap { words: vec![0; len.div_ceil(64)], len }
    }

    /// Bit i is `f(i)`, built a word at a time.
    pub fn from_fn(len: usize, f: impl Fn(usize) -> bool) -> Self {
        let mut words = Vec::with_capacity(len.div_ceil(64));
        for base in (0..len).step_by(64) {
            let mut w = 0u64;
            for b in 0..(len - base).min(64) {
                w |= (f(base + b) as u64) << b;
            }
            words.push(w);
        }
        Bitmap { words, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> bool {
        (self.words[i / 64] >> (i % 64)) & 1 == 1
    }

    pub fn set(&mut self, i: usize) {
        self.words[i / 64] |= 1 << (i % 64);
    }

    pub fn clear(&mut self, i: usize) {
        self.words[i / 64] &= !(1 << (i % 64));
    }

    pub fn push(&mut self, v: bool) {
        if self.len.is_multiple_of(64) {
            self.words.push(0);
        }
        self.len += 1;
        if v {
            self.set(self.len - 1);
        }
    }

    pub fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn and(&mut self, o: &Bitmap) {
        debug_assert_eq!(self.len, o.len);
        for (a, b) in self.words.iter_mut().zip(&o.words) {
            *a &= b;
        }
    }

    pub fn or(&mut self, o: &Bitmap) {
        debug_assert_eq!(self.len, o.len);
        for (a, b) in self.words.iter_mut().zip(&o.words) {
            *a |= b;
        }
    }

    pub fn not(&mut self) {
        for w in &mut self.words {
            *w = !*w;
        }
        let r = self.len % 64;
        if r != 0 {
            if let Some(last) = self.words.last_mut() {
                *last &= (1u64 << r) - 1;
            }
        }
    }

    /// Set bits in ascending order.
    pub fn ones(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(i, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let b = w.trailing_zeros();
                w &= w - 1;
                Some(i as u32 * 64 + b)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Bitmap;

    #[test]
    fn ops_match_a_bool_vector() {
        let n = 200;
        let a: Vec<bool> = (0..n).map(|i| i % 3 == 0).collect();
        let b: Vec<bool> = (0..n).map(|i| i % 5 < 2).collect();
        let (ba, bb) = (Bitmap::from_fn(n, |i| a[i]), Bitmap::from_fn(n, |i| b[i]));
        let mut and = ba.clone();
        and.and(&bb);
        let mut or = ba.clone();
        or.or(&bb);
        let mut not = ba.clone();
        not.not();
        for i in 0..n {
            assert_eq!(and.get(i), a[i] && b[i]);
            assert_eq!(or.get(i), a[i] || b[i]);
            assert_eq!(not.get(i), !a[i]);
        }
        assert_eq!(not.count(), a.iter().filter(|x| !**x).count());
        let ones: Vec<u32> = ba.ones().collect();
        assert_eq!(ones, (0..n as u32).filter(|i| i % 3 == 0).collect::<Vec<_>>());
        let mut p = Bitmap::new(0);
        for &x in &a {
            p.push(x);
        }
        assert_eq!(p, ba);
    }
}

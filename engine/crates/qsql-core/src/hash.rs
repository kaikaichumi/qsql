//! Hashing for the engine's own tables. The standard library's default (SipHash) costs more
//! than the lookup it serves when the keys are a term of a few bytes or a number, and the
//! write path does hundreds of such lookups per chunk. This is a multiply-xorshift mixer,
//! seeded once per process so the tables' layouts are not predictable from the keys alone.
//! Nothing may depend on a table's iteration order (it differs from run to run, as it did
//! with the default hasher).

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

/// A full-avalanche mix of 64 bits.
#[inline]
pub fn mix(x: u64) -> u64 {
    let x = (x ^ (x >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^ (x >> 32)
}

#[derive(Clone, Copy)]
pub struct Mix(u64);

impl Hasher for Mix {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let mut words = bytes.chunks_exact(8);
        for w in &mut words {
            h = mix(h ^ u64::from_le_bytes(w.try_into().unwrap()));
        }
        let rest = words.remainder();
        if !rest.is_empty() {
            let mut b = [0u8; 8];
            b[..rest.len()].copy_from_slice(rest);
            h = mix(h ^ u64::from_le_bytes(b) ^ ((rest.len() as u64) << 56));
        }
        self.0 = h;
    }

    #[inline]
    fn write_u8(&mut self, x: u8) {
        self.0 = mix(self.0 ^ x as u64);
    }

    #[inline]
    fn write_u32(&mut self, x: u32) {
        self.0 = mix(self.0 ^ x as u64);
    }

    #[inline]
    fn write_u64(&mut self, x: u64) {
        self.0 = mix(self.0 ^ x);
    }

    #[inline]
    fn write_usize(&mut self, x: usize) {
        self.0 = mix(self.0 ^ x as u64);
    }
}

fn seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| std::collections::hash_map::RandomState::new().build_hasher().finish())
}

#[derive(Clone, Copy, Default)]
pub struct Seeded;

impl BuildHasher for Seeded {
    type Hasher = Mix;

    #[inline]
    fn build_hasher(&self) -> Mix {
        Mix(seed())
    }
}

/// A hash map with the fast hasher.
pub type FastMap<K, V> = HashMap<K, V, Seeded>;

/// The hash of a slice of characters (a token), unseeded: for tables that live for one call.
#[inline]
pub fn chars(t: &[char]) -> u64 {
    let mut h = t.len() as u64;
    for &c in t {
        h = mix(h ^ c as u64);
    }
    h
}

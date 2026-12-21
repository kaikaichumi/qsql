//! The engine's allocator: the system's, with two things in front of it.
//!
//! It measures the engine's own heap, so the memory budget is kept against what is actually
//! allocated (columns, maps, dictionaries, pool pages) rather than against an estimate.
//!
//! And a thread that works for the engine (`keep_blocks`) keeps the small blocks it freed
//! last for the next allocation of their size: a statement asks for some dozens of them (a
//! row, its values, its key) and gives them back when it ends, and the system's heap takes
//! longer over one than the engine over what is put into it. A thread keeps at most `KEPT`
//! blocks of a size and gives all of them back when it ends.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, UnsafeCell};
use std::sync::atomic::{AtomicIsize, Ordering};

pub struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

/// Sizes are kept in steps of this many bytes, which is also what every block is aligned to.
const STEP: usize = 16;
/// Blocks up to this size are kept.
const LARGEST: usize = 512;
const SIZES: usize = LARGEST / STEP;
/// How many blocks of one size a thread keeps.
const KEPT: u32 = 64;
/// How far a thread's count may be ahead of `LIVE`.
const UNTOLD: isize = 32 << 10;

/// The blocks of one size a thread keeps: a list through the blocks themselves.
#[derive(Clone, Copy)]
struct Blocks {
    first: *mut u8,
    n: u32,
}

struct Local {
    sizes: UnsafeCell<[Blocks; SIZES]>,
    /// Bytes allocated less those freed that `LIVE` does not know of yet.
    untold: Cell<isize>,
    /// The thread keeps blocks: from `keep_blocks` until it ends.
    on: Cell<bool>,
}

/// Gives the thread's blocks back when the thread ends.
struct Ends;

thread_local! {
    // (Nothing here is dropped, so the allocator may use it at any time: a thread-local that
    // is asks the allocator for memory when it is first used, in some versions of Rust.)
    static LOCAL: Local = const { Local { sizes: UnsafeCell::new([Blocks { first: std::ptr::null_mut(), n: 0 }; SIZES]), untold: Cell::new(0), on: Cell::new(false) } };
    static ENDS: Ends = const { Ends };
}

/// From now on the calling thread keeps the small blocks it frees.
pub fn keep_blocks() {
    if !LOCAL.with(|t| t.on.get()) && ENDS.try_with(|_| ()).is_ok() {
        LOCAL.with(|t| t.on.set(true));
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        LOCAL.with(|t| {
            t.on.set(false);
            LIVE.fetch_add(t.untold.take(), Ordering::Relaxed);
            // SAFETY: nobody else refers to the lists of this thread. A block of a list was
            // allocated with the layout `whole` says, and its first bytes are the place of
            // the next one.
            unsafe {
                for (i, b) in (*t.sizes.get()).iter_mut().enumerate() {
                    while !b.first.is_null() {
                        let next = *(b.first as *mut *mut u8);
                        System.dealloc(b.first, whole(i));
                        b.first = next;
                    }
                    b.n = 0;
                }
            }
        });
    }
}

/// Which list a block belongs to; None: the system's alone.
fn size_of(l: &Layout) -> Option<usize> {
    (l.size() <= LARGEST && l.size() > 0 && l.align() <= STEP).then(|| (l.size() - 1) / STEP)
}

/// The layout blocks of a list are allocated with.
fn whole(size: usize) -> Layout {
    // SAFETY: the alignment is a power of two, and the size at most `LARGEST`.
    unsafe { Layout::from_size_align_unchecked((size + 1) * STEP, STEP) }
}

#[inline]
fn count(t: &Local, by: isize) {
    if !t.on.get() {
        LIVE.fetch_add(by, Ordering::Relaxed);
        return;
    }
    let n = t.untold.get() + by;
    if n.abs() >= UNTOLD {
        t.untold.set(0);
        LIVE.fetch_add(n, Ordering::Relaxed);
    } else {
        t.untold.set(n);
    }
}

// SAFETY: every block comes from the system's allocator, and one of a size that is kept always
// with the layout `whole` says, whatever the caller's was; a kept block is in exactly one list
// and nobody else's.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LOCAL.with(|t| {
            count(t, l.size() as isize);
            let Some(size) = size_of(&l) else { return unsafe { System.alloc(l) } };
            // (the list of a thread that keeps nothing is empty)
            let b = unsafe { &mut (*t.sizes.get())[size] };
            let p = b.first;
            if p.is_null() {
                return unsafe { System.alloc(whole(size)) };
            }
            b.first = unsafe { *(p as *mut *mut u8) };
            b.n -= 1;
            p
        })
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if size_of(&l).is_none() {
            LOCAL.with(|t| count(t, l.size() as isize));
            return unsafe { System.alloc_zeroed(l) };
        }
        let p = unsafe { self.alloc(l) };
        if !p.is_null() {
            unsafe { p.write_bytes(0, l.size()) };
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LOCAL.with(|t| {
            count(t, -(l.size() as isize));
            let Some(size) = size_of(&l) else { return unsafe { System.dealloc(p, l) } };
            let b = unsafe { &mut (*t.sizes.get())[size] };
            if b.n >= KEPT || !t.on.get() {
                return unsafe { System.dealloc(p, whole(size)) };
            }
            unsafe { *(p as *mut *mut u8) = b.first };
            b.first = p;
            b.n += 1;
        })
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { Layout::from_size_align_unchecked(new_size, l.align()) };
        let (from, to) = (size_of(&l), size_of(&new));
        if from == to {
            LOCAL.with(|t| count(t, new_size as isize - l.size() as isize));
            // (a block of a list has the room already)
            return if from.is_some() { p } else { unsafe { System.realloc(p, l, new_size) } };
        }
        let q = unsafe { self.alloc(new) };
        if !q.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(p, q, l.size().min(new_size));
                self.dealloc(p, l);
            }
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Bytes currently allocated by this process through the Rust allocator (what a thread has
/// not told yet aside: less than `UNTOLD`).
pub fn live_bytes() -> usize {
    LIVE.load(Ordering::Relaxed).max(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept() -> u32 {
        LOCAL.with(|t| unsafe { (*t.sizes.get()).iter().map(|b| b.n).sum() })
    }

    #[test]
    fn blocks_are_kept_by_a_thread_that_asks_and_given_back_when_it_ends() {
        let before = live_bytes() as isize;
        let texts = std::thread::spawn(|| {
            drop(vec![1u8; 100]);
            assert_eq!(kept(), 0, "a thread that did not ask keeps nothing");
            keep_blocks();
            let held: Vec<Vec<u8>> = (0..1000).map(|i| vec![i as u8; 1 + i % 700]).collect();
            assert!(held.iter().enumerate().all(|(i, v)| v.len() == 1 + i % 700 && v.iter().all(|b| *b == i as u8)));
            drop(held);
            let n = kept();
            assert!(n > 100 && n <= KEPT * SIZES as u32, "{n}");
            // what grows through the sizes keeps its content, what shrinks too
            let mut v: Vec<u32> = Vec::new();
            for i in 0..5000 {
                v.push(i);
                if i % 1000 == 999 {
                    v.shrink_to_fit();
                }
            }
            assert!(v.iter().enumerate().all(|(i, x)| i as u32 == *x));
            let z = vec![0u64; 40];
            assert!(z.iter().all(|x| *x == 0), "a kept block is cleared when it is to be zero");
            // (freed by another thread than the one that allocated them)
            (0..200).map(|i| format!("text {i}")).collect::<Vec<_>>()
        })
        .join()
        .unwrap();
        assert!(texts.iter().enumerate().all(|(i, t)| *t == format!("text {i}")));
        drop(texts);
        // (other tests run beside this one: only a leak of everything would show)
        assert!((live_bytes() as isize - before).abs() < 512 << 20);
    }
}

//! A lock that is granted in the order it was asked for.
//!
//! `std::sync::Mutex` promises no order: the thread that unlocks one may lock it again before
//! the thread woken for it has run, and on some platforms it nearly always does (macOS says
//! so of its lock: "an unlocker can potentially immediately reacquire the lock before a
//! woken up waiter gets an opportunity to attempt to acquire the lock ... starvation of
//! waiters a possibility"). The commit lock was such a mutex, and a thread that wrote one
//! statement after another kept it from everybody else. Measured on Windows: a statement
//! of another thread waited for some thirty of its commits, one time in ten for more than a
//! hundred. On macOS a switch to a new generation, 50 ms into such writing, found 333
//! chunks still waiting for vectors the background thread had embedded and not got to
//! store (`the_background_thread_builds_a_generation` in `tests/generations.rs` failed that
//! way in one run of three); that this is the same cause is concluded, not measured there.
//!
//! Here every call takes a number, and the lock goes to the numbers in order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::Thread;

pub(crate) struct FairLock {
    turns: Mutex<Turns>,
    /// A thread panicked while it held the lock: what it was doing is half done, and `lock`
    /// panics from then on, as `Mutex::lock().unwrap()` does.
    poisoned: AtomicBool,
}

struct Turns {
    /// The number the next call gets.
    next: u64,
    /// The number whose turn it is (it holds the lock, or nobody has asked yet).
    serving: u64,
    /// The threads that wait, in the order of their numbers: `serving + 1 ..= next - 1`.
    parked: VecDeque<(u64, Thread)>,
}

/// The lock, held; released when dropped.
pub(crate) struct FairGuard<'a> {
    lock: &'a FairLock,
    /// The thread was already unwinding when it took the lock.
    panicking: bool,
}

impl FairLock {
    pub(crate) fn new() -> Self {
        FairLock { turns: Mutex::new(Turns { next: 0, serving: 0, parked: VecDeque::new() }), poisoned: AtomicBool::new(false) }
    }

    fn turns(&self) -> MutexGuard<'_, Turns> {
        // held for a few instructions that cannot panic
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the lock when the calls before this one have had it.
    pub(crate) fn lock(&self) -> FairGuard<'_> {
        let mut t = self.turns();
        let mine = t.next;
        t.next += 1;
        if t.serving != mine {
            t.parked.push_back((mine, std::thread::current()));
            // `park` may return for no reason, and for an `unpark` meant for something else
            while t.serving != mine {
                drop(t);
                std::thread::park();
                t = self.turns();
            }
        }
        drop(t);
        let guard = FairGuard { lock: self, panicking: std::thread::panicking() };
        if self.poisoned.load(Ordering::SeqCst) {
            // dropping the guard passes the turn on: those after this one panic as well
            panic!("a thread panicked while it held this lock");
        }
        guard
    }

    /// How many calls wait for the lock.
    /// The lock if nobody holds it or waits for it.
    pub(crate) fn try_lock(&self) -> Option<FairGuard<'_>> {
        let mut t = self.turns();
        if t.serving != t.next {
            return None;
        }
        t.next += 1;
        drop(t);
        Some(FairGuard { lock: self, panicking: std::thread::panicking() })
    }

    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.turns().parked.len()
    }
}

impl Drop for FairGuard<'_> {
    fn drop(&mut self) {
        if !self.panicking && std::thread::panicking() {
            self.lock.poisoned.store(true, Ordering::SeqCst);
        }
        let mut t = self.lock.turns();
        t.serving += 1;
        let serving = t.serving;
        let next = if t.parked.front().is_some_and(|(n, _)| *n == serving) { t.parked.pop_front() } else { None };
        drop(t);
        if let Some((_, thread)) = next {
            thread.unpark();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "waited 30 s for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_lock_goes_to_the_calls_in_their_order() {
        let lock = Arc::new(FairLock::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = lock.lock();
        let threads: Vec<_> = (0..6)
            .map(|k| {
                let (l, o) = (lock.clone(), order.clone());
                let thread = std::thread::spawn(move || {
                    let _g = l.lock();
                    o.lock().unwrap().push(k);
                    // long enough for a thread that came later to overtake, if it could
                    std::thread::sleep(Duration::from_millis(2));
                });
                until("the thread to wait for the lock", || lock.waiting() == k + 1);
                thread
            })
            .collect();
        assert!(order.lock().unwrap().is_empty(), "the lock is held");
        drop(held);
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(lock.waiting(), 0);
    }

    /// What a mutex does not promise: the thread that had the lock and asks again at once
    /// comes after the thread that was waiting, every time.
    #[test]
    fn asking_again_at_once_does_not_overtake_a_thread_that_waits() {
        let lock = Arc::new(FairLock::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let mut held = lock.lock();
        let other = {
            let (l, o, stop) = (lock.clone(), order.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let _g = l.lock();
                    o.lock().unwrap().push("other");
                }
            })
        };
        for _ in 0..200 {
            until("the other thread to wait for the lock", || lock.waiting() == 1);
            drop(held);
            held = lock.lock();
            order.lock().unwrap().push("this");
        }
        stop.store(true, Ordering::SeqCst);
        drop(held);
        other.join().unwrap();
        let order = order.lock().unwrap();
        // Never two turns of this thread in a row: the other one was waiting each time. (Two
        // of the other thread in a row do happen, when it is back for the lock before this
        // thread has got from `drop` to `lock`: it asked first then.)
        assert_eq!(order.iter().filter(|who| **who == "this").count(), 200);
        assert!(order.windows(2).all(|pair| pair != ["this", "this"]), "{order:?}");
        assert_eq!(order[0], "other");
    }

    #[test]
    fn a_panic_while_holding_the_lock_makes_it_panic_from_then_on() {
        let lock = Arc::new(FairLock::new());
        let l = lock.clone();
        let panicked = std::thread::spawn(move || {
            let _g = l.lock();
            panic!("in the middle of something");
        })
        .join();
        assert!(panicked.is_err());
        for _ in 0..2 {
            let l = lock.clone();
            assert!(std::thread::spawn(move || drop(l.lock())).join().is_err(), "the lock was handed out after a panic");
        }
        // a lock that was only ever held to the end is not affected
        let fine = FairLock::new();
        drop(fine.lock());
        drop(fine.lock());
    }
}

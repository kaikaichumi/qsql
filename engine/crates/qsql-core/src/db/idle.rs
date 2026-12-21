//! A checkpoint for a database that has nothing to do. Commits are checkpointed after so many
//! bytes of log, or when what waits for a checkpoint takes a share of the memory budget. A
//! program that loads a few thousand passages reaches neither, and kept them in memory as
//! they are while they can change (some ten times their text) until it closed the file. Once
//! it pauses, they are written, and the memory goes back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::Core;

/// What waits for a checkpoint has to take this much memory for the checkpoint to be worth it.
const WORTH: usize = 4 << 20;
/// No commit for this long, and no statement either: readers wait while it is written.
const QUIET: Duration = Duration::from_secs(1);
/// No commit for this long: it is written although statements go on reading.
const QUIET_COMMITS: Duration = Duration::from_secs(10);
/// How often the thread that keeps up with other processes looks.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// What was last seen of a database that may be pausing.
pub(super) struct Idle {
    /// A statement read since the last look.
    read: AtomicBool,
    seen: Mutex<Seen>,
}

struct Seen {
    looked: Instant,
    csn: u64,
    /// When the last commit and the last statement were noticed.
    commit: Instant,
    statement: Instant,
    /// The commits up to `csn` were looked at: written, or not worth it.
    done: bool,
}

impl Idle {
    pub fn new() -> Idle {
        let now = Instant::now();
        Idle { read: AtomicBool::new(false), seen: Mutex::new(Seen { looked: now, csn: 0, commit: now, statement: now, done: true }) }
    }

    /// A statement reads. (Written only when it was not set, so that readers in many threads
    /// do not take the flag from each other.)
    pub fn statement(&self) {
        if !self.read.load(Ordering::Relaxed) {
            self.read.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the database has paused after commits nobody looked at yet; `csn` is the one it
    /// is at.
    fn paused(&self, csn: u64, now: Instant) -> bool {
        let mut s = self.seen.lock().unwrap();
        if now - s.looked < LOOK_EVERY {
            return false;
        }
        s.looked = now;
        if self.read.swap(false, Ordering::Relaxed) {
            s.statement = now;
        }
        if csn != s.csn {
            (s.csn, s.commit, s.done) = (csn, now, false);
        }
        if s.done || now - s.commit < QUIET || (now - s.statement < QUIET && now - s.commit < QUIET_COMMITS) {
            return false;
        }
        s.done = true;
        true
    }

    /// Nothing was committed or read for a while.
    pub fn resting(&self) -> bool {
        let s = self.seen.lock().unwrap();
        let now = Instant::now();
        !self.read.load(Ordering::Relaxed) && now.saturating_duration_since(s.commit) > QUIET && now.saturating_duration_since(s.statement) > QUIET
    }
}

impl Core {
    /// Checkpoint when the database has paused and it is worth it. Called every few
    /// milliseconds by the thread that keeps up with the other processes of the file; any of
    /// them may do it, the others move to the new checkpoint. Not where log is kept for
    /// replicas: after its primary has been started again, a replica gets the log since the
    /// last checkpoint only, and one that was away meanwhile would have to be copied anew.
    pub(super) fn checkpoint_when_idle(&self, csn: u64) {
        if !self.idle.paused(csn, Instant::now()) || self.read_only || self.poisoned.load(Ordering::SeqCst) || self.keeps_log() || !self.worth_it() {
            return;
        }
        let written = self.serial().and_then(|_serial| if self.worth_it() { self.checkpoint_locked() } else { Ok(()) });
        if written.is_err() {
            // (the commits are durable in the log; the next checkpoint tries again)
            *self.checkpoint_errors.lock().unwrap() += 1;
        }
    }

    fn worth_it(&self) -> bool {
        self.state.read().unwrap().dirty_bytes() >= WORTH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_is_seen_once_after_each_run_of_commits() {
        let idle = Idle::new();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert!(!idle.paused(0, at(5000)), "nothing was committed");
        assert!(!idle.paused(3, at(5200)), "a commit just now");
        assert!(!idle.paused(3, at(6100)));
        assert!(idle.paused(3, at(6300)), "a second without a commit or a statement");
        assert!(!idle.paused(3, at(9000)), "these commits were looked at");
        // statements go on reading: ten seconds
        assert!(!idle.paused(4, at(10_000)));
        for ms in (10_200..20_000).step_by(200) {
            idle.statement();
            assert!(!idle.paused(4, at(ms)), "{ms}");
        }
        idle.statement();
        assert!(idle.paused(4, at(20_100)));
        // and commits that go on coming are no pause at all
        for i in 0..100 {
            assert!(!idle.paused(5 + i, at(21_000 + 500 * i)));
        }
    }
}

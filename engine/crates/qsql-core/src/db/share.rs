//! A file several processes have open at once (see `store::coord`). Every process is a
//! replica of the file's own log: it keeps its state in memory as one process alone does,
//! and before each statement it applies what the others have committed since, the frames
//! they made durable and published. A writer takes the file's write transaction and its
//! commit lock from the other processes as well as from the threads of its own, appends,
//! publishes, applies. A checkpoint never waits for a reader: it is written into free pages
//! as always, and the pages of the checkpoints other processes still read are kept out of
//! every allocation until they move on (re-base) or end.
//!
//! What a process does here, protocol by protocol, and what its death at any point leaves:
//! - Open: under INIT, where it finds the shared block by its name; alone (PRESENT taken
//!   exclusively) it recovers the file as one process always did, makes what it replayed
//!   durable and publishes it, and makes the shared block new; otherwise it joins the block
//!   the others share. Either way it takes a slot and pins the published checkpoint. Dead
//!   in the middle: INIT and the slot are free again.
//! - A statement: one load of the published commit, and when it is ahead of the state, the
//!   frames up to it are read and applied (`fresh`). When the log it was reading was taken
//!   again, the state is built anew from the newest checkpoint (`rebase`).
//! - A commit: TXN (the transaction) and COMMIT; the state is brought to the newest commit,
//!   frames and checkpoints a dead process left durable but did not publish are adopted
//!   (made durable, published); then append, sync, publish, apply. Dead before the publish:
//!   the next holder of COMMIT adopts the frame, or overwrites it if it is torn.
//! - A checkpoint: from a state at the newest commit and checkpoint, with the pages pinned
//!   by others excluded; published after its superblock is durable.
//! - Close: under INIT, the last process to leave does what one process alone did at close
//!   (a checkpoint, a compaction), and takes the shared block's name away where it would
//!   outlive every process; the others leave the log to whoever stays.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{apply_logged, apply_steps, prepare_logged, Core, Prepared};
use crate::error::{Error, Result};
use crate::state::State;
use crate::store::coord::{self, embed_byte, lock_until, queue_byte, slot_byte, Coord, Mode, COMMIT, INIT, PRESENT, REPLICA, SLOTS, TXN};
use crate::store::{Cursor, Followed, Store, Superblock};

/// Whether a file is opened to be shared with other processes unless the options say
/// otherwise (`Options.processes`).
pub(crate) const SHARE_BY_DEFAULT: bool = true;

/// How often the follower thread looks whether there is anything to do: commits of others
/// to apply, a newer checkpoint to move to, a lock another process waits for.
const FOLLOW_EVERY: Duration = Duration::from_millis(10);
/// The same while this process does nothing with the file (it then holds no lock another
/// one could wait for): a program that only has a database open wakes the processor ten
/// times a second for it, not a hundred.
const REST: Duration = Duration::from_millis(100);
/// Every this many rounds the follower thread clears the slots of processes that died.
const REAP_EVERY: u64 = 100;

/// What a process that shares its file with others has besides.
pub(crate) struct Share {
    pub(crate) coord: Arc<dyn Coord>,
    slot: usize,
    token: u64,
    /// Which of the slot's two pins holds the checkpoint the state was built from.
    place: AtomicUsize,
    /// This process holds TXN (changed under `Core.txn`) and COMMIT (under `commit_lock`).
    txn_held: AtomicBool,
    commit_held: AtomicBool,
    /// The tickets this process holds in the lines for TXN and COMMIT (u64::MAX: none).
    tickets: [AtomicU64; 2],
    /// One follow at a time; a commit of this process appends, publishes and applies under
    /// it too: the state and the store's place in the log move together.
    follow: Mutex<()>,
    /// One re-base at a time; a checkpoint of this process runs under it too.
    rebase: Mutex<()>,
    /// The commit the state is at, read without the state's lock.
    applied: AtomicU64,
    /// The pages in use in the checkpoints other processes pin, by sequence number.
    dirs: Mutex<std::collections::HashMap<u64, Arc<Vec<u64>>>>,
    /// The checkpoint the file was at when this process opened it: the last process to
    /// close compacts the file if others wrote to it meanwhile.
    opened_seq: u64,
    /// This process is a replica (it holds REPLICA).
    replica: bool,
    /// The follower thread: stop, and its handle.
    stop: Arc<(Mutex<bool>, Condvar)>,
    follower: Mutex<Option<JoinHandle<()>>>,
    /// Rounds of the follower thread.
    steps: AtomicU64,
    counts: Counts,
}

/// What a process has done to keep up with the others, for tests and status.
#[derive(Default)]
struct Counts {
    followed: AtomicU64,
    rebases: AtomicU64,
    adopted_commits: AtomicU64,
    adopted_checkpoints: AtomicU64,
}

/// What a process that shares its file has done to keep up with the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sharing {
    /// Commits of other processes applied.
    pub followed: u64,
    /// States built anew from a newer checkpoint.
    pub rebases: u64,
    /// Commits and checkpoints a dead process left unpublished, published by this one.
    pub adopted_commits: u64,
    pub adopted_checkpoints: u64,
    /// The processes that have the file open (as the shared block counts them).
    pub members: u64,
}

/// Held while a process opens or closes the file.
pub(crate) struct Init<'a>(&'a dyn Coord);

impl<'a> Init<'a> {
    pub(crate) fn take(coord: &'a dyn Coord, path: &std::path::Path, timeout: Duration) -> Result<Init<'a>> {
        if !lock_until(coord, INIT, Mode::Exclusive, Instant::now() + timeout)? {
            return Err(Error::Busy(format!("{}: another process has been opening or closing the file for {timeout:?}", path.display())));
        }
        let init = Init(coord);
        // the block the file's processes share is found now and not before: a process that
        // was the last to close while this one waited has taken the block's name with it
        coord.attach()?;
        Ok(init)
    }
}

impl Drop for Init<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock(INIT);
    }
}

impl Share {
    /// Join the processes of the file (or, `alone`, be the first: the shared block is made
    /// new). Called under INIT.
    ///
    /// `retain`: bytes of completed log this process keeps for replicas (whoever checkpoints
    /// keeps the most any process asks for). `replica`: this process is one; while it has
    /// the file the others do not write it.
    pub(crate) fn join(coord: Arc<dyn Coord>, store: &Store, alone: bool, path: &std::path::Path, retain: u64, replica: bool) -> Result<Share> {
        let block = coord.block();
        // a process that opened it read-only (Unix; on Windows the share modes keep it out)
        if !coord.try_lock(coord::READER, Mode::Exclusive)? {
            return Err(Error::Busy(format!("{} is open read-only in another process; while it is, nobody opens it to write", path.display())));
        }
        coord.unlock(coord::READER)?;
        let token = if alone {
            let token = coord::new_token();
            block.init(store.uuid(), token);
            block.commit_csn.store(store.tip(), Ordering::SeqCst);
            block.checkpoint_seq.store(store.epoch(), Ordering::SeqCst);
            token
        } else {
            let token = block.token();
            if !block.made_for(store.uuid()) || !coord::token_matches(&*coord, token)? {
                return Err(Error::Busy(format!(
                    "{} is open in another process that shares no memory with this one (another container, another IPC namespace or another Windows session); processes that share a file must run where they can share memory",
                    path.display()
                )));
            }
            if !coord.try_lock(PRESENT, Mode::Shared)? {
                return Err(Error::Busy(format!("{}: the processes that have it open could not be joined", path.display())));
            }
            token
        };
        if replica {
            if !coord.try_lock(REPLICA, Mode::Exclusive)? {
                return Err(Error::Busy(format!("{} is a replica's file, and another replica has it open", path.display())));
            }
            block.replica.store(coord.pid(), Ordering::SeqCst);
        }
        coord::hold_token(&*coord, token)?;
        let Some(slot) = (0..SLOTS).find(|&i| coord.try_lock(slot_byte(i), Mode::Exclusive).unwrap_or(false)) else {
            coord::release_token(&*coord, token);
            return Err(Error::Busy(format!("{}: {SLOTS} processes have it open already", path.display())));
        };
        let s = &block.slots[slot];
        s.clear_all();
        s.pid.store(coord.pid(), Ordering::SeqCst);
        s.retain.store(retain, Ordering::SeqCst);
        block.members.fetch_add(1, Ordering::SeqCst);
        if alone {
            let sb = store.superblock();
            s.set(0, sb.seq, sb.directory);
            block.pins_changed();
        }
        let opened_seq = block.checkpoint_seq.load(Ordering::SeqCst);
        Ok(Share {
            coord,
            slot,
            token,
            place: AtomicUsize::new(0),
            txn_held: AtomicBool::new(false),
            commit_held: AtomicBool::new(false),
            tickets: [AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)],
            follow: Mutex::new(()),
            rebase: Mutex::new(()),
            applied: AtomicU64::new(store.tip()),
            dirs: Mutex::new(Default::default()),
            opened_seq,
            replica,
            stop: Arc::new((Mutex::new(false), Condvar::new())),
            follower: Mutex::new(None),
            steps: AtomicU64::new(0),
            counts: Counts::default(),
        })
    }

    /// Pin the published checkpoint in place `which` of this process's slot: from here on
    /// no process writes over its pages until it is unpinned. The pin and a checkpoint's
    /// publication meet like two flags: either the writer of the next checkpoint sees the
    /// pin when it looks for pins after publishing, or this process sees the newer
    /// checkpoint and pins that one.
    pub(crate) fn pin(&self, store: &Store, which: usize) -> Result<Superblock> {
        let block = self.coord.block();
        let slot = &block.slots[self.slot];
        loop {
            if !self.coord.alive() {
                return Err(Error::Storage("the process was killed".into()));
            }
            let x = block.checkpoint_seq.load(Ordering::SeqCst);
            if let Some(sb) = store.superblock_at(x)? {
                slot.set(which, x, sb.directory);
                block.pins_changed();
                if block.checkpoint_seq.load(Ordering::SeqCst) == x {
                    return Ok(sb);
                }
                slot.clear(which);
                block.pins_changed();
            } else if block.checkpoint_seq.load(Ordering::SeqCst) == x {
                // the slot of the published checkpoint is written over only by the one after
                // the next, which is published after the next
                return Err(Error::Corrupt("superblock".into(), format!("the published checkpoint {x} is not intact in the file")));
            }
        }
    }

    fn unpin(&self, which: usize) {
        if !self.coord.alive() {
            return;
        }
        let block = self.coord.block();
        block.slots[self.slot].clear(which);
        block.pins_changed();
    }

    /// Whether this process keeps TXN and COMMIT between uses: while it is alone and nobody
    /// waits for them, which costs a transaction no system call.
    fn sticky(&self) -> bool {
        let block = self.coord.block();
        block.members.load(Ordering::SeqCst) <= 1 && block.waiting.load(Ordering::SeqCst) == 0
    }

    /// Take TXN (`which` 0) or COMMIT (1), which another process may hold, waiting in line
    /// until `deadline`; whoever keeps it between uses sees the wait and lets it go.
    fn take(&self, which: usize, deadline: Instant) -> Result<bool> {
        let byte = [TXN, COMMIT][which];
        let block = self.coord.block();
        let q = &block.queues[which];
        // nobody in line: the lock as it is
        if q.next.load(Ordering::SeqCst) == q.now.load(Ordering::SeqCst) && self.coord.try_lock(byte, Mode::Exclusive)? {
            return Ok(true);
        }
        block.waiting.fetch_add(1, Ordering::SeqCst);
        let got = self.wait_in_line(which, byte, deadline);
        block.waiting.fetch_sub(1, Ordering::SeqCst);
        got
    }

    fn wait_in_line(&self, which: usize, byte: u64, deadline: Instant) -> Result<bool> {
        let q = &self.coord.block().queues[which];
        let mut pause = Duration::from_micros(50);
        'ticket: loop {
            let t = q.next.fetch_add(1, Ordering::SeqCst);
            // held while this process waits with the ticket and while it holds the lock (a
            // byte still held by a ticket a whole round of them before: another ticket)
            if !self.coord.try_lock(queue_byte(which, t), Mode::Exclusive)? {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                self.coord.wait(pause);
                continue;
            }
            // the place in line last seen: the wait starts short again whenever it moves
            let mut seen = u64::MAX;
            let mut spins = 0u32;
            loop {
                let now = q.now.load(Ordering::SeqCst);
                if now != seen {
                    seen = now;
                    spins = 0;
                    pause = Duration::from_micros(50);
                }
                if now > t {
                    // passed over before its byte was taken: a new ticket
                    self.coord.unlock(queue_byte(which, t))?;
                    continue 'ticket;
                }
                if now == t {
                    if self.coord.try_lock(byte, Mode::Exclusive)? {
                        self.tickets[which].store(t, Ordering::SeqCst);
                        return Ok(true);
                    }
                } else if self.coord.try_lock(queue_byte(which, now), Mode::Exclusive)? {
                    // the ticket being served has nobody behind it any more: its process
                    // gave up waiting or died
                    let _ = q.now.compare_exchange(now, now + 1, Ordering::SeqCst, Ordering::SeqCst);
                    self.coord.unlock(queue_byte(which, now))?;
                    continue;
                }
                if Instant::now() >= deadline {
                    // out of the line; whoever comes after this ticket goes on
                    let _ = q.now.compare_exchange(t, t + 1, Ordering::SeqCst, Ordering::SeqCst);
                    self.coord.unlock(queue_byte(which, t))?;
                    return Ok(false);
                }
                if t - now <= 1 && spins < 2000 {
                    // next, or the one after: the holder lets go within a commit, and a sleep
                    // (a millisecond, give or take, on some systems) would make every turn
                    // cost one
                    spins += 1;
                    std::thread::yield_now();
                } else {
                    self.coord.wait(pause);
                    pause = (pause * 2).min(Duration::from_millis(2));
                }
            }
        }
    }

    /// Let go of TXN (`which` 0) or COMMIT (1), and of the ticket it was taken with: the
    /// next in line is served.
    fn let_go(&self, which: usize) {
        if !self.coord.alive() {
            return;
        }
        let _ = self.coord.unlock([TXN, COMMIT][which]);
        let t = self.tickets[which].swap(u64::MAX, Ordering::SeqCst);
        if t != u64::MAX {
            let q = &self.coord.block().queues[which];
            let _ = q.now.compare_exchange(t, t + 1, Ordering::SeqCst, Ordering::SeqCst);
            let _ = self.coord.unlock(queue_byte(which, t));
        }
    }
}

impl Share {
    /// Let the other processes have the file's write transaction, if this one holds it.
    fn give_back_txn(&self) {
        if self.txn_held.load(Ordering::SeqCst) && self.coord.alive() {
            self.coord.block().txn_owner.store(0, Ordering::SeqCst);
            self.let_go(0);
            self.txn_held.store(false, Ordering::SeqCst);
        }
    }
}

/// This process's commit lock and, shared, the file's COMMIT, with the state at the newest
/// commit and checkpoint (see `Core::serial`).
pub(crate) struct Serial<'a> {
    core: &'a Core,
    _lock: crate::fair::FairGuard<'a>,
}

impl Drop for Serial<'_> {
    fn drop(&mut self) {
        if let Some(sh) = &self.core.share {
            if sh.commit_held.load(Ordering::SeqCst) && !sh.sticky() {
                sh.let_go(1);
                sh.commit_held.store(false, Ordering::SeqCst);
            }
        }
    }
}

impl Core {
    /// The right to write the file: this process's commit lock, and, where the file is
    /// shared, the file's COMMIT; the state is then at the newest commit and checkpoint,
    /// and what a dead process left durable and unpublished is adopted.
    pub(crate) fn serial(&self) -> Result<Serial<'_>> {
        let lock = self.commit_lock.lock();
        let Some(sh) = &self.share else { return Ok(Serial { core: self, _lock: lock }) };
        self.not_a_replicas()?;
        let kept = sh.commit_held.load(Ordering::SeqCst);
        if !kept {
            let timeout = self.busy_timeout();
            if !sh.take(1, Instant::now() + timeout)? {
                return Err(Error::Busy(format!("another process has been writing to the file for {timeout:?}; this one gave up waiting")));
            }
            sh.commit_held.store(true, Ordering::SeqCst);
        }
        let serial = Serial { core: self, _lock: lock };
        // kept since the last time (alone): nobody else can have written meanwhile
        if !kept {
            self.ready_to_write()?;
        }
        Ok(serial)
    }

    /// A process that is not the replica of a replica's file does not write it: its commits
    /// come from the primary. (A replica that has died leaves the file to the others.)
    fn not_a_replicas(&self) -> Result<()> {
        let sh = self.share.as_ref().expect("shared");
        let block = sh.coord.block();
        if sh.replica || block.replica.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        if sh.coord.try_lock(REPLICA, Mode::Exclusive)? {
            block.replica.store(0, Ordering::SeqCst);
            sh.coord.unlock(REPLICA)?;
            return Ok(());
        }
        Err(Error::Invalid(format!("{} is the file of a replica, which another process has open: its commits come from its primary, and here it is read and not written", self.path.display())))
    }

    /// Take the file's write transaction for the transaction this thread has just begun
    /// in this process, and bring the state to the newest commit.
    pub(crate) fn begin_shared(&self, deadline: Instant) -> Result<()> {
        let Some(sh) = &self.share else { return Ok(()) };
        let taken = if let Err(e) = self.not_a_replicas() {
            Err(e)
        } else if sh.txn_held.load(Ordering::SeqCst) {
            Ok(true)
        } else {
            sh.take(0, deadline).inspect(|&got| {
                if got {
                    sh.txn_held.store(true, Ordering::SeqCst);
                }
            })
        };
        let ready = match taken {
            // a process that held the write transaction died with it: what it wrote and did
            // not publish is adopted before this transaction reads anything (it could be a
            // commit that another process would otherwise adopt in the middle of this one,
            // whose statements had read the state before it)
            Ok(true) if sh.coord.block().txn_owner.load(Ordering::SeqCst) != sh.coord.pid() && sh.coord.block().txn_owner.load(Ordering::SeqCst) != 0 => self.serial().map(drop).map(|_| {
                sh.coord.block().txn_owner.store(sh.coord.pid(), Ordering::SeqCst);
            }),
            Ok(true) => {
                sh.coord.block().txn_owner.store(sh.coord.pid(), Ordering::SeqCst);
                self.fresh()
            }
            Ok(false) => Err(Error::Busy(format!("another process has held the write transaction for {:?}; this one gave up waiting", self.busy_timeout()))),
            Err(e) => Err(e),
        };
        let ready = ready.and_then(|_| {
            // the transaction reads the catalog of the newest commit
            let catalog = self.state.read().unwrap().tables.catalog.clone();
            self.in_txn(|t| {
                t.overlay = crate::table::Overlay::new(catalog);
                Ok(())
            })
        });
        if ready.is_err() {
            let mut txn = self.txn.lock().unwrap();
            *txn = None;
            self.txn_over.notify_all();
            self.txn_ended(&txn);
        }
        ready
    }

    /// The transaction of this process is over (the caller holds `txn` and it is None): the
    /// file's write transaction goes back to the other processes, unless this one keeps it.
    pub(crate) fn txn_ended(&self, txn: &Option<super::Txn>) {
        let Some(sh) = &self.share else { return };
        if txn.is_none() && !sh.sticky() {
            sh.give_back_txn();
        }
    }

    /// Bring the state to the newest commit another process has published: one load when
    /// there is none. Every statement begins with it.
    pub(crate) fn fresh(&self) -> Result<()> {
        let Some(sh) = &self.share else { return Ok(()) };
        let published = sh.coord.block().commit_csn.load(Ordering::Acquire);
        if published <= sh.applied.load(Ordering::Acquire) {
            return Ok(());
        }
        self.check_poison()?;
        // what the others committed may leave chunks waiting for a model of this process
        if !self.embedders.read().unwrap().is_empty() {
            self.wake();
        }
        {
            let _f = sh.follow.lock().unwrap();
            match self.store.follow(Some(published), |csn, payload| self.apply_foreign(csn, payload)) {
                Ok(Followed::Reached) => return Ok(()),
                Ok(Followed::Broken) => {}
                Err(e) => {
                    self.poisoned.store(true, Ordering::SeqCst);
                    return Err(e);
                }
            }
        }
        // the log this process was reading was taken again: from the newest checkpoint
        let _r = sh.rebase.lock().unwrap();
        self.rebase_locked()
    }

    /// Claim retrieval index `id` for embedding among the processes (see `claim_embedding`).
    pub(crate) fn claim_shared(&self, id: u32, wait: bool) -> Result<bool> {
        let sh = self.share.as_ref().expect("shared");
        let byte = embed_byte(id);
        if wait {
            Ok(lock_until(&*sh.coord, byte, Mode::Exclusive, Instant::now() + self.busy_timeout())?)
        } else {
            Ok(sh.coord.try_lock(byte, Mode::Exclusive)?)
        }
    }

    pub(crate) fn unclaim_shared(&self, id: u32) {
        if let Some(sh) = &self.share {
            let _ = sh.coord.unlock(embed_byte(id));
        }
    }

    /// Apply a commit another process made: decoded and analyzed under the read lock, so
    /// that readers wait only for the change itself.
    fn apply_foreign(&self, csn: u64, payload: &[u8]) -> Result<()> {
        let sh = self.share.as_ref().expect("shared");
        let commit = {
            let st = self.state.read().unwrap();
            prepare_logged(&st, csn, payload)?
        };
        let mut st = self.state.write().unwrap();
        apply_steps(&mut st, commit, csn)?;
        sh.applied.store(csn, Ordering::Release);
        sh.counts.followed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Append a commit, publish it, apply it: under `follow`, so that no other thread of
    /// this process reads the frame as another process's in between.
    pub(super) fn append_and_apply(&self, csn: u64, frame: Vec<u8>, commit: Prepared) -> Result<()> {
        let sh = self.share.as_ref();
        let _f = sh.map(|sh| sh.follow.lock().unwrap());
        if sh.is_some() {
            self.exclude()?;
        }
        {
            let _p = crate::prof::span(crate::prof::P::WalAppend);
            self.store.wal_append_frame(csn, frame)?;
        }
        if let Some(sh) = sh {
            if !sh.coord.alive() {
                return Err(Error::Storage("the process was killed".into()));
            }
            sh.coord.block().publish_commit(csn);
        }
        let applied = {
            let _p = crate::prof::span(crate::prof::P::Apply);
            let mut state = self.state.write().unwrap();
            apply_steps(&mut state, commit, csn)
        };
        if let Err(e) = applied {
            // the commit is durable; the state in memory is not trusted any more
            self.poisoned.store(true, Ordering::SeqCst);
            return Err(e);
        }
        if let Some(sh) = sh {
            sh.applied.store(csn, Ordering::Release);
        }
        Ok(())
    }

    /// Under COMMIT: adopt what a dead process left durable and unpublished (a checkpoint,
    /// frames after the published commit), bring the state to the newest commit and
    /// checkpoint, and work out the pages other processes pin.
    fn ready_to_write(&self) -> Result<()> {
        let sh = self.share.as_ref().expect("shared");
        let block = sh.coord.block();
        self.check_poison()?;
        let _r = sh.rebase.lock().unwrap();
        // a checkpoint written by a process that did not live to publish it
        let newest = self.store.superblocks()?.into_iter().map(|s| s.seq).max().unwrap_or(0);
        if !sh.coord.alive() {
            return Err(Error::Storage("the process was killed".into()));
        }
        if newest > block.checkpoint_seq.load(Ordering::SeqCst) {
            self.store.sync_now()?;
            block.publish_checkpoint(newest);
            sh.counts.adopted_checkpoints.fetch_add(1, Ordering::Relaxed);
        }
        loop {
            {
                let _f = sh.follow.lock().unwrap();
                if self.store.epoch() == block.checkpoint_seq.load(Ordering::SeqCst) {
                    let published = block.commit_csn.load(Ordering::SeqCst);
                    let followed = self.store.follow(Some(published), |csn, payload| self.apply_foreign(csn, payload));
                    match followed {
                        Ok(Followed::Reached) => {
                            // frames after it: a commit whose process died before publishing it
                            if self.store.more_after_tip()? {
                                self.store.sync_now()?;
                                let before = self.store.tip();
                                if let Err(e) = self.store.follow(None, |csn, payload| self.apply_foreign(csn, payload)) {
                                    self.poisoned.store(true, Ordering::SeqCst);
                                    return Err(e);
                                }
                                block.publish_commit(self.store.tip());
                                sh.counts.adopted_commits.fetch_add(self.store.tip() - before, Ordering::Relaxed);
                            }
                            return self.exclude();
                        }
                        Ok(Followed::Broken) => {}
                        Err(e) => {
                            self.poisoned.store(true, Ordering::SeqCst);
                            return Err(e);
                        }
                    }
                }
            }
            self.rebase_locked()?;
        }
    }

    /// Keep the pages of the checkpoints other processes pin out of this process's
    /// allocations (under `follow`, before anything is allocated). Worked out again when a
    /// checkpoint was published or a pin changed since; a slot whose process is dead is
    /// cleared on the way.
    fn exclude(&self) -> Result<()> {
        let sh = self.share.as_ref().expect("shared");
        if !sh.coord.alive() {
            return Err(Error::Storage("the process was killed".into()));
        }
        let block = sh.coord.block();
        let key = (block.checkpoint_seq.load(Ordering::SeqCst), block.slots_version.load(Ordering::SeqCst));
        if self.store.excluded_for() == Some(key) {
            return Ok(());
        }
        let current = self.store.epoch();
        let mut bits: Vec<u64> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut dirs = sh.dirs.lock().unwrap();
        for (i, slot) in block.slots.iter().enumerate() {
            let pins: Vec<_> = slot.pins().into_iter().filter(|(e, _)| *e != current).collect();
            if pins.is_empty() {
                continue;
            }
            if i != sh.slot && sh.coord.try_lock(slot_byte(i), Mode::Exclusive)? {
                // its process is gone
                if slot.pid.swap(0, Ordering::SeqCst) != 0 {
                    block.members.fetch_sub(1, Ordering::SeqCst);
                }
                slot.clear_all();
                block.pins_changed();
                sh.coord.unlock(slot_byte(i))?;
                continue;
            }
            for (epoch, dir) in pins {
                if !seen.insert(epoch) {
                    continue;
                }
                let used = match dirs.get(&epoch) {
                    Some(u) => u.clone(),
                    None => {
                        let u = Arc::new(self.store.directory_used(dir)?);
                        dirs.insert(epoch, u.clone());
                        u
                    }
                };
                if bits.len() < used.len() {
                    bits.resize(used.len(), 0);
                }
                for (b, u) in bits.iter_mut().zip(used.iter()) {
                    *b |= u;
                }
            }
        }
        dirs.retain(|e, _| seen.contains(e));
        // and the log segments kept for replicas
        for (page, n) in block.kept() {
            for q in page..page + n {
                let w = (q / 64) as usize;
                if bits.len() <= w {
                    bits.resize(w + 1, 0);
                }
                bits[w] |= 1 << (q % 64);
            }
        }
        self.store.set_excluded(bits, Some(key));
        Ok(())
    }

    /// The state built anew from the newest checkpoint, then swapped for this one: the
    /// commits since are read from that checkpoint's place in the log. The state it
    /// replaces goes on serving statements (and following the log) while it is built.
    /// The caller holds `rebase`.
    pub(crate) fn rebase_locked(&self) -> Result<()> {
        let sh = self.share.as_ref().expect("shared");
        let block = sh.coord.block();
        loop {
            self.check_poison()?;
            let old_place = sh.place.load(Ordering::SeqCst);
            let place = 1 - old_place;
            let sb = sh.pin(&self.store, place)?;
            if sb.seq == self.store.epoch() {
                sh.unpin(place);
                // nothing newer to start from: the log is followed from where it is
                let _f = sh.follow.lock().unwrap();
                let published = block.commit_csn.load(Ordering::SeqCst);
                return match self.store.follow(Some(published), |csn, payload| self.apply_foreign(csn, payload))? {
                    Followed::Reached => Ok(()),
                    Followed::Broken => {
                        self.poisoned.store(true, Ordering::SeqCst);
                        Err(Error::Corrupt("log".into(), format!("the log ends before commit {published}, which another process published")))
                    }
                };
            }
            let d = self.store.read_directory(&sb)?;
            self.store.merge_epoch(&d);
            let mut cur = Cursor::at(&sb);
            let mut state = State::restore(State::decode_snapshot(&self.store.read_blob(sb.snapshot)?)?, self.store.clone(), self.memory_budget.is_none(), self.layout)?;
            if state.csn != sb.csn {
                return Err(Error::Corrupt("snapshot".into(), format!("snapshot at csn {} but the checkpoint says {}", state.csn, sb.csn)));
            }
            let upto = block.commit_csn.load(Ordering::SeqCst);
            if self.store.follow_from(&mut cur, Some(upto), |csn, payload| apply_logged(&mut state, csn, payload))? == Followed::Broken {
                // a checkpoint newer still came meanwhile: the pages read for this one go from
                // the pool, now that nobody keeps them from being written over
                sh.unpin(place);
                drop(state);
                self.store.sweep_pool();
                continue;
            }
            let f = sh.follow.lock().unwrap();
            // what the state it replaces has read meanwhile
            let at = sh.applied.load(Ordering::SeqCst);
            if at > cur.tip() && self.store.follow_from(&mut cur, Some(at), |csn, payload| apply_logged(&mut state, csn, payload))? == Followed::Broken {
                drop(f);
                sh.unpin(place);
                drop(state);
                self.store.sweep_pool();
                continue;
            }
            {
                let mut st = self.state.write().unwrap();
                state.carry_from(&mut st);
                std::mem::swap(&mut *st, &mut state);
                self.store.install_epoch(sb, d, cur, &block.kept());
                sh.applied.store(st.csn, Ordering::Release);
            }
            sh.place.store(place, Ordering::SeqCst);
            sh.unpin(old_place);
            // no state reads the pages of the checkpoint before any more: others may write
            // over them now, and what the pool holds of them goes
            self.store.sweep_pool();
            drop(f);
            drop(state);
            self.rebudget();
            sh.counts.rebases.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }

    /// After a checkpoint of this process is durable: published, pinned by this process in
    /// place of the one before, and the pages others still read of that one kept out of
    /// the allocations; then its freed pages go back.
    pub(crate) fn checkpoint_written(&self, released: crate::store::Released) -> Result<()> {
        if let Some(sh) = &self.share {
            if !sh.coord.alive() {
                return Err(Error::Storage("the process was killed".into()));
            }
            let sb = self.store.superblock();
            // what it kept of the log for replicas, before anyone allocates after it
            sh.coord.block().set_kept(&self.store.kept_segments());
            sh.coord.block().publish_checkpoint(sb.seq);
            sh.coord.block().slots[sh.slot].set(sh.place.load(Ordering::SeqCst), sb.seq, sb.directory);
            sh.coord.block().pins_changed();
            self.exclude()?;
        }
        self.store.release(released);
        Ok(())
    }

    /// The locks of a checkpoint: `rebase` and `follow` (no re-base or follow of this
    /// process moves the store meanwhile).
    pub(crate) fn checkpoint_guards(&self) -> Option<(std::sync::MutexGuard<'_, ()>, std::sync::MutexGuard<'_, ()>)> {
        self.share.as_ref().map(|sh| (sh.rebase.lock().unwrap(), sh.follow.lock().unwrap()))
    }

    /// Under `checkpoint_guards`, before a checkpoint allocates: the pages others pin are
    /// worked out, and the log it keeps for replicas is the most any process asks for.
    pub(crate) fn before_checkpoint(&self) -> Result<()> {
        if let Some(sh) = &self.share {
            self.exclude()?;
            let most = sh.coord.block().slots.iter().filter(|s| s.pid.load(Ordering::SeqCst) != 0).map(|s| s.retain.load(Ordering::SeqCst)).max().unwrap_or(0);
            self.store.set_log_retention(most);
        }
        Ok(())
    }

    /// After VACUUM's compactions: the other processes move to the newest checkpoint within
    /// a moment (their follower threads re-base), and the pages they still read of the one
    /// before come free with that. Wait for that until `deadline`, then cut what is free at
    /// the end of the file. A process that does not move (suspended) keeps its pages, and
    /// VACUUM frees less.
    pub(crate) fn cut_after_others(&self, deadline: Instant) -> Result<()> {
        let Some(sh) = &self.share else { return Ok(()) };
        let block = sh.coord.block();
        loop {
            let current = block.checkpoint_seq.load(Ordering::SeqCst);
            let behind = block.slots.iter().enumerate().any(|(i, s)| {
                i != sh.slot && s.pins().iter().any(|(e, _)| *e != current) && !sh.coord.try_lock(slot_byte(i), Mode::Exclusive).map(|free| free && sh.coord.unlock(slot_byte(i)).is_ok()).unwrap_or(false)
            });
            if !behind || Instant::now() >= deadline {
                break;
            }
            sh.coord.wait(Duration::from_millis(2));
        }
        let _guards = self.checkpoint_guards();
        self.exclude()?;
        self.store.truncate_tail()?;
        Ok(())
    }

    /// The log kept for replicas ends with the session (the last one's to close).
    pub(crate) fn end_retention(&self) {
        self.store.set_log_retention(0);
        if let Some(sh) = &self.share {
            sh.coord.block().slots[sh.slot].retain.store(0, Ordering::SeqCst);
        }
    }

    /// Whether other processes have the file open (as far as the shared block knows).
    pub(crate) fn others(&self) -> bool {
        self.share.as_ref().is_some_and(|sh| sh.coord.block().members.load(Ordering::SeqCst) > 1)
    }

    /// What the follower thread does every `FOLLOW_EVERY`: let go of the locks another
    /// process waits for, apply the commits of others, and move to a newer checkpoint (the
    /// pages of the one before can be used again once nobody pins it).
    fn follow_step(&self) {
        let Some(sh) = &self.share else { return };
        if sh.steps.fetch_add(1, Ordering::Relaxed) % REAP_EVERY == 0 {
            self.reap();
        }
        if (!sh.sticky() || self.idle.resting()) && (sh.txn_held.load(Ordering::SeqCst) || sh.commit_held.load(Ordering::SeqCst)) {
            // not while a commit of this process is under way: it holds TXN until its commit
            // is published, although its transaction has left `txn` by then
            if let Some(_g) = self.commit_lock.try_lock() {
                if sh.txn_held.load(Ordering::SeqCst) {
                    let txn = self.txn.lock().unwrap();
                    if txn.is_none() && self.txn_line.lock().unwrap().1.is_empty() {
                        sh.give_back_txn();
                    }
                }
                if sh.commit_held.load(Ordering::SeqCst) {
                    sh.let_go(1);
                    sh.commit_held.store(false, Ordering::SeqCst);
                }
            }
        }
        if self.poisoned.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.fresh();
        if self.store.epoch() != sh.coord.block().checkpoint_seq.load(Ordering::SeqCst) {
            if let Ok(_r) = sh.rebase.try_lock() {
                let _ = self.rebase_locked();
            }
        }
        self.checkpoint_when_idle(sh.applied.load(Ordering::Acquire));
    }

    /// Whether any process of the file keeps log for replicas.
    pub(super) fn keeps_log(&self) -> bool {
        self.share.as_ref().is_some_and(|sh| sh.coord.block().slots.iter().any(|s| s.pid.load(Ordering::SeqCst) != 0 && s.retain.load(Ordering::SeqCst) > 0))
    }

    /// Clear the slots of processes that died (their slot's lock is free): they count no
    /// more among the file's processes, and one that is alone again keeps its locks between
    /// uses again.
    fn reap(&self) {
        let Some(sh) = &self.share else { return };
        let block = sh.coord.block();
        for (i, s) in block.slots.iter().enumerate() {
            if i == sh.slot || s.pid.load(Ordering::SeqCst) == 0 || !sh.coord.alive() {
                continue;
            }
            if sh.coord.try_lock(slot_byte(i), Mode::Exclusive).unwrap_or(false) {
                // (one that is joining or leaving holds the lock while its pid is set)
                if s.pid.swap(0, Ordering::SeqCst) != 0 {
                    s.clear_all();
                    block.members.fetch_sub(1, Ordering::SeqCst);
                    block.pins_changed();
                }
                let _ = sh.coord.unlock(slot_byte(i));
            }
        }
    }

    /// Start the follower thread (see `follow_step`).
    pub(crate) fn start_follower(core: &Arc<Core>) {
        let Some(sh) = &core.share else { return };
        *sh.stop.0.lock().unwrap() = false;
        let weak = Arc::downgrade(core);
        let stop = sh.stop.clone();
        let handle = std::thread::Builder::new()
            .name("qsql-follow".into())
            .spawn(move || {
                let mut every = FOLLOW_EVERY;
                loop {
                    {
                        let (lock, cv) = &*stop;
                        let g = lock.lock().unwrap();
                        let g = cv.wait_timeout_while(g, every, |s| !*s).unwrap().0;
                        if *g {
                            return;
                        }
                    }
                    let Some(core) = weak.upgrade() else { return };
                    core.follow_step();
                    every = if core.idle.resting() { REST } else { FOLLOW_EVERY };
                }
            })
            .expect("spawn the follower thread");
        *sh.follower.lock().unwrap() = Some(handle);
    }

    pub(crate) fn stop_follower(&self) {
        let Some(sh) = &self.share else { return };
        {
            let (lock, cv) = &*sh.stop;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let handle = sh.follower.lock().unwrap().take();
        if let Some(h) = handle {
            // (the thread may be the one dropping the last reference)
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }

    /// As the database closes: whether this process is the last of the file's (then it does
    /// what one process alone did at close). Takes INIT, held until `left`.
    pub(crate) fn last_to_leave(&self) -> Option<(bool, Init<'_>)> {
        let sh = self.share.as_ref()?;
        let init = Init::take(&*sh.coord, &self.path, self.busy_timeout()).ok()?;
        let _ = sh.coord.unlock(PRESENT);
        let alone = sh.coord.try_lock(PRESENT, Mode::Exclusive).unwrap_or(false);
        Some((alone, init))
    }

    /// What this process has done to keep up with the others; None for a file it has alone.
    pub fn sharing_counts(&self) -> Option<Sharing> {
        let sh = self.share.as_ref()?;
        let c = &sh.counts;
        Some(Sharing {
            followed: c.followed.load(Ordering::Relaxed),
            rebases: c.rebases.load(Ordering::Relaxed),
            adopted_commits: c.adopted_commits.load(Ordering::Relaxed),
            adopted_checkpoints: c.adopted_checkpoints.load(Ordering::Relaxed),
            members: sh.coord.block().members.load(Ordering::Relaxed),
        })
    }

    /// Whether the file was written to while this process had it open, by it or another.
    pub(crate) fn cluster_wrote(&self) -> bool {
        self.share.as_ref().is_some_and(|sh| sh.coord.block().checkpoint_seq.load(Ordering::SeqCst) != sh.opened_seq)
    }

    /// The process lets go of the file: its slot, its locks, and with the last process the
    /// shared block's name.
    pub(crate) fn left(&self, alone: bool) {
        let Some(sh) = &self.share else { return };
        if !sh.coord.alive() {
            return;
        }
        let block = sh.coord.block();
        let s = &block.slots[sh.slot];
        s.clear_all();
        s.pid.store(0, Ordering::SeqCst);
        block.pins_changed();
        block.members.fetch_sub(1, Ordering::SeqCst);
        if sh.txn_held.swap(false, Ordering::SeqCst) {
            block.txn_owner.store(0, Ordering::SeqCst);
            sh.let_go(0);
        }
        if sh.commit_held.swap(false, Ordering::SeqCst) {
            sh.let_go(1);
        }
        if sh.replica {
            block.replica.store(0, Ordering::SeqCst);
            let _ = sh.coord.unlock(REPLICA);
        }
        coord::release_token(&*sh.coord, sh.token);
        let _ = sh.coord.unlock(slot_byte(sh.slot));
        if alone {
            sh.coord.forget();
        }
        let _ = sh.coord.unlock(PRESENT);
    }
}

/// Open a file another process may have open: the state at the published checkpoint and
/// commit. Called with INIT held, which it lets go as soon as this process is pinned.
pub(crate) fn join_state(store: &Arc<Store>, share: &Share, init: Init<'_>, keep: bool, layout: crate::state::Layout) -> Result<State> {
    let block = share.coord.block();
    let mut init = Some(init);
    // what `Store::open` read went through the pool, from the newest checkpoint in the file,
    // which need not be the one pinned here
    store.clear_pool();
    loop {
        let sb = share.pin(store, 0)?;
        drop(init.take());
        if store.epoch() != sb.seq {
            store.load_epoch(sb)?;
        }
        let mut state = State::restore(State::decode_snapshot(&store.read_blob(sb.snapshot)?)?, store.clone(), keep, layout)?;
        if state.csn != sb.csn {
            return Err(Error::Corrupt("snapshot".into(), format!("snapshot at csn {} but the checkpoint says {}", state.csn, sb.csn)));
        }
        let published = block.commit_csn.load(Ordering::SeqCst);
        if store.follow(Some(published), |csn, payload| apply_logged(&mut state, csn, payload))? == Followed::Reached {
            share.applied.store(state.csn, Ordering::SeqCst);
            return Ok(state);
        }
        // a newer checkpoint came, and the log after this one was taken again; nothing read
        // of this one is kept from being written over any more
        share.unpin(0);
        drop(state);
        store.clear_pool();
    }
}

/// The process that finds itself alone recovers the file as one process alone always did,
/// and what it replayed becomes durable before it is published.
pub(crate) fn recovered(store: &Store, replayed: usize) -> Result<()> {
    if replayed > 0 {
        store.sync_now()?;
    }
    Ok(())
}

/// Let PRESENT be shared once the first process is set up (under INIT, so nobody takes it
/// exclusively in between).
pub(crate) fn present_shared(coord: &dyn Coord) -> Result<()> {
    coord.unlock(PRESENT)?;
    if !coord.try_lock(PRESENT, Mode::Shared)? {
        return Err(Error::Busy("the file's processes could not be joined".into()));
    }
    Ok(())
}

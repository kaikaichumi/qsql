//! The page store: one file of 16 KiB pages holding a logical write-ahead log of committed
//! operations and checkpointed snapshots of the derived state.
//!
//! Page 0 holds the header and two superblocks. A superblock names the latest checkpoint: the
//! snapshot blob, the page directory (which pages are used, their expected checksums) and the
//! position in the log from which to replay. Checkpoints write out of place: new pages are
//! written and synced, then a superblock with a higher sequence number, so a crash at any point
//! leaves either the old or the new checkpoint intact. The log is a chain of segments; every
//! frame carries the commit sequence number and a checksum chained to the previous frame, so
//! replay stops at the first frame a crash tore or lost and a stale frame can never be taken
//! for a new one. A commit is one frame and one sync.
//!
//! Pages are read through a bounded pool (the memory budget); a page written by a checkpoint
//! is verified against its expected checksum when it is read, a frame against its own.

pub mod coord;
pub mod io;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use io::Io;

pub const PAGE: usize = 16 * 1024;
const BLOCK: usize = 4096;
const FILE_MAGIC: &[u8; 8] = b"QSQL-E5\0";
pub const FORMAT_VERSION: u32 = 1;
const SB_MAGIC: u32 = 0x5153_5342;
const SB_LEN: usize = 96;
const WAL_MAGIC: u32 = 0x4C41_5751;
const FRAME_HDR: usize = 24;
/// Bytes a caller of `Store::wal_append_frame` leaves at the start of its frame.
pub const WAL_FRAME_HEADER: usize = FRAME_HDR;
const LINK_LEN: usize = FRAME_HDR + 8;
const KIND_COMMIT: u8 = 1;
const KIND_LINK: u8 = 2;
/// The pages of a log segment at most (1 MiB), unless one commit needs more.
pub const SEGMENT_PAGES: u32 = 64;
/// The log's segment in a new file, and the one a compaction leaves a file with. The
/// segments after it are each twice as long as the one before, up to `SEGMENT_PAGES`
/// (`next_segment`): the log takes a megabyte of a file once a megabyte has been written
/// to it, and of a file that holds little it takes little. (Until 0.14.0 every segment
/// was a megabyte: a database with one row in it was a file of a megabyte, and what a
/// compaction could not do was find the log 64 free pages in a row before the end the
/// file could have. A segment's length has always been written beside its place, so
/// those versions' files are read as they are, and their segments are left behind like
/// any other.)
pub const FIRST_SEGMENT_PAGES: u32 = 1;

/// The pages of the segment the log goes on in after one of `pages`.
fn next_segment(pages: u32) -> u32 {
    pages.saturating_mul(2).clamp(FIRST_SEGMENT_PAGES, SEGMENT_PAGES)
}
/// Blobs up to this size share pages; larger ones get pages of their own.
const SLAB_LIMIT: usize = PAGE / 2;
/// Shared pages a checkpoint keeps open at once: a small blob goes into the one it fills
/// best, so that what is left of a page after blobs of a few thousand bytes (the long rows of
/// a table) is taken by smaller ones instead of staying empty.
const OPEN_SLABS: usize = 8;
/// A shared page with less room than this is written out: hardly anything would fit.
const SLAB_FULL: usize = PAGE - 32;
/// A compaction may write the blobs of a shared page with fewer live bytes than this again
/// (`Store::sparse_pages`), if this much of what was written to the page has died.
const SPARSE: usize = PAGE * 3 / 4;
const SPARSE_DEAD: usize = PAGE / 8;
/// How many such pages are read to tell whether writing them again is worth it.
const SPARSE_SAMPLE: usize = 256;
/// See `Checkpoint.hint`.
const HINTS: usize = 65;
/// The pool never shrinks below this many pages, whatever the budget.
const MIN_POOL_PAGES: usize = 64;

/// Plain row element types a page can be viewed as.
///
/// # Safety
/// Implementors must be valid for every bit pattern and have alignment at most 8.
pub unsafe trait Pod: Copy + Default + 'static {}
unsafe impl Pod for u8 {}
unsafe impl Pod for i8 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl Pod for i64 {}
unsafe impl Pod for f32 {}

pub fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: u8 has no alignment or validity requirements; the length is the byte size
    unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 8) }
}

pub fn as_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as above, and every byte pattern is a valid u64
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, words.len() * 8) }
}

/// One cached page, shared with the pool; viewable as rows of any `Pod` type. The page bytes
/// are an allocation of exactly one page (the shared header lives apart), so the allocator
/// does not round every frame up to the next size class.
#[derive(Clone)]
pub struct PageBuf(Arc<Box<[u64]>>);

/// A page-sized buffer allocated once, filled in place, then shared.
fn page_buf(fill: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<PageBuf> {
    let mut words = vec![0u64; PAGE / 8].into_boxed_slice();
    fill(as_bytes_mut(&mut words))?;
    Ok(PageBuf(Arc::new(words)))
}

impl PageBuf {
    pub fn bytes(&self) -> &[u8] {
        as_bytes(&self.0)
    }

    pub fn as_slice<T: Pod>(&self) -> &[T] {
        let n = self.0.len() * 8 / std::mem::size_of::<T>();
        // SAFETY: the buffer is 8-aligned, T is Pod (any bits valid, align <= 8), n fits
        unsafe { std::slice::from_raw_parts(self.0.as_ptr() as *const T, n) }
    }
}

/// Where a blob lives: `len` bytes from byte `off` of page `page` (continuing into the pages
/// that follow), with its checksum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub page: u32,
    pub off: u32,
    pub len: u32,
    pub crc: u32,
}

impl BlobRef {
    pub const NONE: BlobRef = BlobRef { page: 0, off: 0, len: 0, crc: 0 };

    pub fn is_none(&self) -> bool {
        self.len == 0
    }

    /// The reference as four words of a row.
    pub fn to_words(&self, out: &mut [u32]) {
        out[0] = self.page;
        out[1] = self.off;
        out[2] = self.len;
        out[3] = self.crc;
    }

    pub fn from_words(s: &[u32]) -> BlobRef {
        BlobRef { page: s[0], off: s[1], len: s[2], crc: s[3] }
    }

    fn pages(&self) -> u32 {
        if self.len as usize > SLAB_LIMIT {
            (self.len as usize).div_ceil(PAGE) as u32
        } else {
            0
        }
    }
}

/// The log position a checkpoint replays from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalPos {
    pub page: u32,
    pub off: u32,
    pub seg_pages: u32,
    pub prev_crc: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Superblock {
    pub seq: u64,
    pub csn: u64,
    pub snapshot: BlobRef,
    pub directory: BlobRef,
    pub wal: WalPos,
    pub pages: u32,
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn get_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put_ref(b: &mut [u8], at: usize, r: BlobRef) {
    put_u32(b, at, r.page);
    put_u32(b, at + 4, r.off);
    put_u32(b, at + 8, r.len);
    put_u32(b, at + 12, r.crc);
}

fn get_ref(b: &[u8], at: usize) -> BlobRef {
    BlobRef { page: get_u32(b, at), off: get_u32(b, at + 4), len: get_u32(b, at + 8), crc: get_u32(b, at + 12) }
}

impl Superblock {
    fn encode(&self, uuid: &[u8; 16]) -> [u8; BLOCK] {
        let mut b = [0u8; BLOCK];
        put_u32(&mut b, 0, SB_MAGIC);
        put_u32(&mut b, 4, FORMAT_VERSION);
        put_u64(&mut b, 8, self.seq);
        put_u64(&mut b, 16, self.csn);
        put_ref(&mut b, 24, self.snapshot);
        put_ref(&mut b, 40, self.directory);
        put_u32(&mut b, 56, self.wal.page);
        put_u32(&mut b, 60, self.wal.off);
        put_u32(&mut b, 64, self.wal.seg_pages);
        put_u32(&mut b, 68, self.wal.prev_crc);
        put_u32(&mut b, 72, self.pages);
        b[76..92].copy_from_slice(uuid);
        let crc = crc32fast::hash(&b[..SB_LEN - 4]);
        put_u32(&mut b, SB_LEN - 4, crc);
        b
    }

    fn decode(b: &[u8], uuid: &[u8; 16]) -> Option<Superblock> {
        if get_u32(b, 0) != SB_MAGIC || get_u32(b, 4) != FORMAT_VERSION || &b[76..92] != uuid {
            return None;
        }
        if crc32fast::hash(&b[..SB_LEN - 4]) != get_u32(b, SB_LEN - 4) {
            return None;
        }
        Some(Superblock {
            seq: get_u64(b, 8),
            csn: get_u64(b, 16),
            snapshot: get_ref(b, 24),
            directory: get_ref(b, 40),
            wal: WalPos { page: get_u32(b, 56), off: get_u32(b, 60), seg_pages: get_u32(b, 64), prev_crc: get_u32(b, 68) },
            pages: get_u32(b, 72),
        })
    }
}

struct Inner {
    /// One bit per page, set when the page is in use.
    used: Vec<u64>,
    pages: u32,
    cursor: u32,
    /// Expected checksum per page; 0 means the page is not checked at page level (log
    /// segments, pages of large blobs, which carry their own checksum).
    crc: Vec<u32>,
    /// Live bytes of a shared ("slab") page; a slab page is freed when it reaches 0.
    live: Vec<u32>,
    sb: Superblock,
    wal: WalPos,
    wal_since: u64,
    /// Log segments the tail has moved past since the last checkpoint; freed by the next one,
    /// except the newest ones within `retain_bytes`, kept for replicas to read.
    old_segments: Vec<(u32, u32)>,
    /// Completed segments still readable, oldest first.
    retained: Vec<Stretch>,
    retain_bytes: u64,
    /// Where the current segment can be read from.
    seg_start: Start,
    /// The csn of the last commit the log holds as far as this store has read or written
    /// it (the checkpoint's at first).
    tip: u64,
    /// Pages no allocation may take although this epoch's directory shows them free: other
    /// processes still read them, in the checkpoints they pinned (see `coord`). One bit per
    /// page; empty for none.
    excluded: Vec<u64>,
    /// What `excluded` was worked out for (see `Store::set_excluded`); None: it is to be
    /// worked out again before anything is allocated.
    excluded_for: Option<(u64, u64)>,
}

/// Where the frames of a log segment can be read from again, for a replica: its first frame,
/// or, in the segment the log was in when the file was opened, the frame after the
/// checkpoint. (What lies before that in the segment was chained from a value no open
/// knows: read from the segment's first byte it fails its checksum, and until 0.14.0 a
/// file that had been opened handed out no frame of the segment it was opened in, nor of
/// any later one that an earlier frame was missing before.)
#[derive(Clone, Copy, Debug, Default)]
struct Start {
    /// The offset of that frame in the segment.
    off: u32,
    /// The chain value before it.
    prev: u32,
    /// Its csn.
    csn: u64,
}

/// A completed log segment and where it can be read from.
#[derive(Clone, Copy, Debug)]
struct Stretch {
    page: u32,
    pages: u32,
    start: Start,
}

impl Inner {
    fn used(&self, p: u32) -> bool {
        self.used[(p / 64) as usize] >> (p % 64) & 1 == 1
    }

    /// Taken for an allocation: in use, or excluded.
    fn busy(&self, p: u32) -> bool {
        self.busy_word((p / 64) as usize) >> (p % 64) & 1 == 1
    }

    fn busy_word(&self, w: usize) -> u64 {
        self.used[w] | self.excluded.get(w).copied().unwrap_or(0)
    }

    fn set_used(&mut self, p: u32, v: bool) {
        let (w, b) = ((p / 64) as usize, p % 64);
        if v {
            self.used[w] |= 1 << b;
        } else {
            self.used[w] &= !(1 << b);
        }
    }

    fn grow_to(&mut self, pages: u32) {
        if pages > self.pages {
            self.pages = pages;
            self.used.resize((pages as usize).div_ceil(64), 0);
            self.crc.resize(pages as usize, 0);
            self.live.resize(pages as usize, 0);
        }
    }

    /// `n` consecutive free pages, growing the file when there are none.
    fn alloc(&mut self, n: u32) -> u32 {
        debug_assert!(n > 0);
        let (mut start, mut run) = (self.cursor, 0u32);
        let mut p = self.cursor;
        let mut wrapped = false;
        loop {
            if p >= self.pages {
                if wrapped {
                    break;
                }
                wrapped = true;
                p = 1;
                run = 0;
                start = p;
                continue;
            }
            if p % 64 == 0 && self.busy_word((p / 64) as usize) == u64::MAX {
                // a full word: skip it
                run = 0;
                p += 64;
                start = p;
                continue;
            }
            if self.busy(p) {
                run = 0;
                start = p + 1;
            } else {
                run += 1;
                if run == n {
                    for q in start..start + n {
                        self.set_used(q, true);
                    }
                    self.cursor = start + n;
                    return start;
                }
            }
            p += 1;
        }
        let start = self.pages;
        self.grow_to(start + n);
        for q in start..start + n {
            self.set_used(q, true);
        }
        self.cursor = start + n;
        start
    }

    /// The first run of `n` free pages that starts at page `from` or later and lies below
    /// page `below`.
    fn find_run(&self, from: u32, n: u32, below: u32) -> Option<u32> {
        let end = self.pages.min(below);
        let (mut start, mut run) = (from, 0u32);
        let mut p = from.max(1);
        while p < end {
            if p % 64 == 0 && self.busy_word((p / 64) as usize) == u64::MAX {
                run = 0;
                p += 64;
                continue;
            }
            if self.busy(p) {
                run = 0;
            } else {
                if run == 0 {
                    start = p;
                }
                run += 1;
                if run == n {
                    return Some(start);
                }
            }
            p += 1;
        }
        None
    }

    /// `n` pages at the end of the file, which grows by them.
    fn grow(&mut self, n: u32) -> u32 {
        let start = self.pages;
        self.grow_to(start + n);
        for q in start..start + n {
            self.set_used(q, true);
        }
        start
    }

    fn free(&mut self, page: u32, n: u32) {
        for q in page..page + n {
            self.set_used(q, false);
            self.crc[q as usize] = 0;
            self.live[q as usize] = 0;
        }
        if page < self.cursor {
            self.cursor = page;
        }
    }

    /// The page the file could end before, were all that is in use moved together, with
    /// `less` of the pages in use given up: those, and what a checkpoint writes besides,
    /// which is the snapshot, the directory, and the pages that hold the addresses of what
    /// moves (a guess; what finds no room stays where it is).
    fn possible_end(&self, less: u32) -> u32 {
        let used = self.used.iter().map(|w| w.count_ones()).sum::<u32>().saturating_sub(less);
        let reserve = self.sb.snapshot.len.div_ceil(PAGE as u32) + directory_pages_for(self.pages) + used / 64 + 8;
        (used + reserve).clamp(1, self.pages)
    }

    /// The pages that come free when a compaction moves the log into a segment of
    /// `FIRST_SEGMENT_PAGES`: the rest of the segment it is in, unless that one is then
    /// kept for replicas.
    fn log_gain(&self) -> u32 {
        let kept = self.wal.seg_pages as u64 * PAGE as u64 <= self.retain_bytes;
        if kept { 0 } else { self.wal.seg_pages.saturating_sub(FIRST_SEGMENT_PAGES) }
    }

    /// What a compaction does with the log: whether it goes on in a segment of one page,
    /// the page below which that segment is looked for, and the end the file could have
    /// then (see `Store::compaction`).
    fn log_plan(&self) -> (bool, u32, u32) {
        let at = self.wal;
        // out of a segment that comes free by it, out of one made for a large commit, or
        // from where it reaches beyond the end the file could have. Out of a segment that
        // comes free it goes into any free page, the lowest: that segment may be what
        // lies before that end (the first megabyte of a file was its log until 0.14.0),
        // and the next compaction brings the page down into it. Otherwise into a free page
        // before that end, where there is one
        let gain = self.log_gain();
        let low = self.possible_end(gain);
        let below = if gain > 0 { u32::MAX } else { low };
        let moves = (gain > 0 || at.seg_pages > SEGMENT_PAGES || at.page + at.seg_pages > low) && self.find_run(1, FIRST_SEGMENT_PAGES, below).is_some();
        (moves, below, if moves { low } else { self.possible_end(0) })
    }

    /// The directory as it is once `frees` are free, and the pages it covers: all of the
    /// file, or with `trim` (a compaction, which cuts the file after it) the pages up to the
    /// last one in use.
    fn directory_bytes(&self, frees: &[(u32, u32)], trim: bool) -> (Vec<u8>, u32) {
        let mut used = self.used.clone();
        let mut freed = vec![0u64; used.len()];
        for &(page, n) in frees {
            for q in page..page + n {
                used[(q / 64) as usize] &= !(1 << (q % 64));
                freed[(q / 64) as usize] |= 1 << (q % 64);
            }
        }
        let mut pages = self.pages as usize;
        while trim && pages > 1 && used[(pages - 1) / 64] >> ((pages - 1) % 64) & 1 == 0 {
            pages -= 1;
        }
        used.truncate(pages.div_ceil(64));
        let is_freed = |p: usize| freed[p / 64] >> (p % 64) & 1 == 1;
        let mut out = Vec::with_capacity(4 + used.len() * 8 + pages * 8);
        out.extend_from_slice(&(pages as u32).to_le_bytes());
        for w in &used {
            out.extend_from_slice(&w.to_le_bytes());
        }
        for p in 0..pages {
            out.extend_from_slice(&if is_freed(p) { 0 } else { self.crc[p] }.to_le_bytes());
        }
        for p in 0..pages {
            out.extend_from_slice(&if is_freed(p) { 0 } else { self.live[p] }.to_le_bytes());
        }
        (out, pages as u32)
    }

    fn load_directory(&mut self, b: &[u8]) -> Result<()> {
        self.install(Directory::parse(b)?);
        Ok(())
    }

    fn install(&mut self, d: Directory) {
        self.pages = d.pages;
        self.used = d.used;
        self.crc = d.crc;
        self.live = d.live;
        self.cursor = 1;
    }
}

/// A checkpoint's page directory: which pages are in use, their checksums, the live bytes
/// of the shared ones.
pub struct Directory {
    pages: u32,
    used: Vec<u64>,
    crc: Vec<u32>,
    live: Vec<u32>,
}

impl Directory {
    fn parse(b: &[u8]) -> Result<Directory> {
        let corrupt = || Error::Corrupt("page directory".into(), "truncated".into());
        if b.len() < 4 {
            return Err(corrupt());
        }
        let pages = get_u32(b, 0) as usize;
        let words = pages.div_ceil(64);
        if b.len() != 4 + words * 8 + pages * 8 {
            return Err(corrupt());
        }
        let at = 4 + words * 8;
        Ok(Directory {
            pages: pages as u32,
            used: (0..words).map(|i| get_u64(b, 4 + i * 8)).collect(),
            crc: (0..pages).map(|i| get_u32(b, at + i * 4)).collect(),
            live: (0..pages).map(|i| get_u32(b, at + pages * 4 + i * 4)).collect(),
        })
    }

    /// The pages in use, one bit per page.
    pub fn used(&self) -> &[u64] {
        &self.used
    }
}

/// A place in the log, and the segments passed on the way there (see `Store::follow_from`).
#[derive(Clone, Debug)]
pub struct Cursor {
    wal: WalPos,
    start: Start,
    tip: u64,
    passed: Vec<Stretch>,
    bytes: u64,
}

impl Cursor {
    /// Where the replay of checkpoint `sb` begins.
    pub fn at(sb: &Superblock) -> Cursor {
        Cursor { wal: sb.wal, start: Start { off: sb.wal.off, prev: sb.wal.prev_crc, csn: sb.csn + 1 }, tip: sb.csn, passed: Vec::new(), bytes: 0 }
    }

    /// The csn of the last commit read.
    pub fn tip(&self) -> u64 {
        self.tip
    }
}

struct Frame {
    page: u32,
    data: PageBuf,
    referenced: bool,
}

struct PoolInner {
    map: HashMap<u32, usize>,
    frames: Vec<Frame>,
    hand: usize,
}

/// The page cache: clock replacement over at most `budget` pages.
struct Pool {
    inner: Mutex<PoolInner>,
    budget: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Pool {
    fn new(budget: usize) -> Self {
        Pool { inner: Mutex::new(PoolInner { map: HashMap::new(), frames: Vec::new(), hand: 0 }), budget: AtomicUsize::new(budget.max(MIN_POOL_PAGES)), hits: AtomicU64::new(0), misses: AtomicU64::new(0) }
    }

    fn lookup(&self, page: u32) -> Option<PageBuf> {
        let mut g = self.inner.lock().unwrap();
        if let Some(&i) = g.map.get(&page) {
            g.frames[i].referenced = true;
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(g.frames[i].data.clone());
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn insert(&self, page: u32, data: PageBuf) -> PageBuf {
        let budget = self.budget.load(Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        if let Some(&i) = g.map.get(&page) {
            return g.frames[i].data.clone();
        }
        if g.frames.len() < budget {
            g.frames.push(Frame { page, data: data.clone(), referenced: true });
            let i = g.frames.len() - 1;
            g.map.insert(page, i);
            return data;
        }
        // clock: skip frames referenced since the hand last passed them
        loop {
            let i = g.hand;
            g.hand = (g.hand + 1) % g.frames.len();
            if g.frames[i].referenced {
                g.frames[i].referenced = false;
                continue;
            }
            let old = g.frames[i].page;
            g.map.remove(&old);
            g.frames[i] = Frame { page, data: data.clone(), referenced: true };
            g.map.insert(page, i);
            return data;
        }
    }

    fn invalidate(&self, page: u32) {
        let mut g = self.inner.lock().unwrap();
        if let Some(i) = g.map.remove(&page) {
            // leave an empty frame the clock will reuse
            g.frames[i].referenced = false;
            g.frames[i].page = u32::MAX;
        }
    }

    fn shrink(&self) {
        let budget = self.budget.load(Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        if g.frames.len() <= budget {
            // nothing to give back: called after every statement, this must cost nothing
            return;
        }
        while g.frames.len() > budget {
            let f = g.frames.pop().unwrap();
            g.map.remove(&f.page);
        }
        g.map = g.frames.iter().enumerate().filter(|(_, f)| f.page != u32::MAX).map(|(i, f)| (f.page, i)).collect();
        g.hand = 0;
    }
}

/// Counters for status and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub pages: u32,
    pub used_pages: u32,
    pub pool_pages: usize,
    pub pool_budget_pages: usize,
    pub pool_hits: u64,
    pub pool_misses: u64,
    pub checkpoints: u64,
    pub wal_bytes_since_checkpoint: u64,
    pub checkpoint_seq: u64,
}

pub struct Store {
    io: Arc<dyn Io>,
    uuid: [u8; 16],
    inner: Mutex<Inner>,
    pool: Pool,
    poisoned: AtomicBool,
    checkpoints: AtomicU64,
}

fn uuid_now() -> [u8; 16] {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut s = t ^ 0x9E37_79B9_7F4A_7C15 ^ (std::process::id() as u64) << 32;
    let mut out = [0u8; 16];
    for i in 0..2 {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        out[i * 8..(i + 1) * 8].copy_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out
}

fn directory_pages_for(pages: u32) -> u32 {
    let bytes = 4 + (pages as usize).div_ceil(64) * 8 + pages as usize * 8;
    bytes.div_ceil(PAGE) as u32
}

impl Store {
    fn io_err(&self, e: std::io::Error) -> Error {
        self.poisoned.store(true, Ordering::SeqCst);
        Error::Storage(e.to_string())
    }

    fn check_poison(&self) -> Result<()> {
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(Error::Storage("the store failed earlier; reopen the database".into()));
        }
        Ok(())
    }

    fn write(&self, off: u64, data: &[u8]) -> Result<()> {
        self.check_poison()?;
        self.io.write_at(off, data).map_err(|e| self.io_err(e))
    }

    fn sync(&self) -> Result<()> {
        self.check_poison()?;
        self.io.sync().map_err(|e| self.io_err(e))
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.check_poison()?;
        self.io.read_at(off, buf).map_err(|e| self.io_err(e))
    }

    /// A new, empty store with a first checkpoint (no snapshot) and an empty log.
    pub fn create(io: Arc<dyn Io>, pool_budget_pages: usize) -> Result<Store> {
        let uuid = uuid_now();
        let store = Store {
            io,
            uuid,
            inner: Mutex::new(Inner { used: Vec::new(), pages: 0, cursor: 1, crc: Vec::new(), live: Vec::new(), sb: Superblock::default(), wal: WalPos::default(), wal_since: 0, old_segments: Vec::new(), retained: Vec::new(), retain_bytes: 0, seg_start: Start::default(), tip: 0, excluded: Vec::new(), excluded_for: None }),
            pool: Pool::new(pool_budget_pages),
            poisoned: AtomicBool::new(false),
            checkpoints: AtomicU64::new(0),
        };
        let mut header = [0u8; BLOCK];
        header[..8].copy_from_slice(FILE_MAGIC);
        put_u32(&mut header, 8, FORMAT_VERSION);
        put_u32(&mut header, 12, PAGE as u32);
        header[16..32].copy_from_slice(&uuid);
        let crc = crc32fast::hash(&header[..32]);
        put_u32(&mut header, 32, crc);
        store.write(0, &header)?;
        {
            let mut g = store.inner.lock().unwrap();
            g.grow_to(1);
            g.set_used(0, true);
            let seg = g.alloc(FIRST_SEGMENT_PAGES);
            g.wal = WalPos { page: seg, off: 0, seg_pages: FIRST_SEGMENT_PAGES, prev_crc: 0 };
        }
        let sb = store.write_checkpoint(BlobRef::NONE, 0, &[], false)?;
        store.inner.lock().unwrap().sb = sb;
        Ok(store)
    }

    /// Open an existing store: the latest intact checkpoint is selected and its page
    /// directory loaded; the caller reads `snapshot()` and replays the log.
    pub fn open(io: Arc<dyn Io>, pool_budget_pages: usize) -> Result<Store> {
        let mut header = [0u8; BLOCK];
        io.read_at(0, &mut header)?;
        if &header[..8] != FILE_MAGIC {
            return Err(Error::Invalid("not a qsql-e5 file".into()));
        }
        if get_u32(&header, 8) != FORMAT_VERSION || get_u32(&header, 12) != PAGE as u32 || crc32fast::hash(&header[..32]) != get_u32(&header, 32) {
            return Err(Error::Corrupt("header".into(), "bad version, page size or checksum".into()));
        }
        let uuid: [u8; 16] = header[16..32].try_into().unwrap();
        let mut sbs = [0u8; 2 * BLOCK];
        io.read_at(BLOCK as u64, &mut sbs)?;
        let a = Superblock::decode(&sbs[..BLOCK], &uuid);
        let b = Superblock::decode(&sbs[BLOCK..], &uuid);
        let sb = match (a, b) {
            (Some(a), Some(b)) => {
                if a.seq >= b.seq {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return Err(Error::Corrupt("superblock".into(), "neither copy is intact".into())),
        };
        let store = Store {
            io,
            uuid,
            inner: Mutex::new(Inner { used: Vec::new(), pages: 0, cursor: 1, crc: Vec::new(), live: Vec::new(), sb, wal: sb.wal, wal_since: 0, old_segments: Vec::new(), retained: Vec::new(), retain_bytes: 0, seg_start: Start { off: sb.wal.off, prev: sb.wal.prev_crc, csn: sb.csn + 1 }, tip: sb.csn, excluded: Vec::new(), excluded_for: None }),
            pool: Pool::new(pool_budget_pages),
            poisoned: AtomicBool::new(false),
            checkpoints: AtomicU64::new(0),
        };
        let dir = store.read_blob(sb.directory)?;
        store.inner.lock().unwrap().load_directory(&dir)?;
        Ok(store)
    }

    pub fn uuid(&self) -> [u8; 16] {
        self.uuid
    }

    /// The snapshot blob of the latest checkpoint (none in a new store).
    pub fn snapshot(&self) -> BlobRef {
        self.inner.lock().unwrap().sb.snapshot
    }

    /// The commit sequence number the latest checkpoint covers.
    pub fn checkpoint_csn(&self) -> u64 {
        self.inner.lock().unwrap().sb.csn
    }

    /// Keep this many bytes of completed log segments after a checkpoint, readable with
    /// `wal_frames_from` (for replication); the default 0 frees them at the checkpoint.
    pub fn set_log_retention(&self, bytes: u64) {
        self.inner.lock().unwrap().retain_bytes = bytes;
    }

    pub fn log_retention(&self) -> u64 {
        self.inner.lock().unwrap().retain_bytes
    }

    /// The completed log segments kept readable, as (first page, pages).
    pub fn kept_segments(&self) -> Vec<(u32, u32)> {
        self.inner.lock().unwrap().retained.iter().map(|s| (s.page, s.pages)).collect()
    }

    /// Every commit frame with a csn above `after`, from the retained segments and the
    /// current one, oldest first; None if the log that far back is no longer retained.
    /// What is handed out begins with the frame after `after` and has no gap: a caller that
    /// applies it is where this log is, or was told that it cannot get there from here.
    pub fn wal_frames_from(&self, after: u64) -> Result<Option<Vec<(u64, Vec<u8>)>>> {
        let (chain, tail) = {
            let g = self.inner.lock().unwrap();
            let mut chain = g.retained.clone();
            chain.push(Stretch { page: g.wal.page, pages: g.wal.seg_pages, start: g.seg_start });
            (chain, g.wal)
        };
        // the oldest stretch must begin at or before the first wanted frame
        let first_wanted = after + 1;
        let Some(start) = chain.iter().rposition(|s| s.start.csn <= first_wanted) else { return Ok(None) };
        let last = chain.len() - 1;
        let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut hdr = [0u8; FRAME_HDR];
        for (i, s) in chain.iter().enumerate().skip(start) {
            let mut pos = WalPos { page: s.page, off: s.start.off, seg_pages: s.pages, prev_crc: s.start.prev };
            let end = if i == last { tail.off as usize } else { s.pages as usize * PAGE };
            loop {
                let remaining = end.saturating_sub(pos.off as usize);
                if remaining < FRAME_HDR {
                    break;
                }
                let at = pos.page as u64 * PAGE as u64 + pos.off as u64;
                self.read(at, &mut hdr)?;
                let kind = hdr[4];
                let len = get_u32(&hdr, 8) as usize;
                let csn = get_u64(&hdr, 12);
                let crc = get_u32(&hdr, 20);
                if get_u32(&hdr, 0) != WAL_MAGIC || (kind != KIND_COMMIT && kind != KIND_LINK) || len > remaining - FRAME_HDR {
                    break;
                }
                let mut payload = vec![0u8; len];
                self.read(at + FRAME_HDR as u64, &mut payload)?;
                if Self::frame_crc(pos.prev_crc, kind, csn, &payload) != crc {
                    break;
                }
                pos.prev_crc = crc;
                pos.off += (FRAME_HDR + len) as u32;
                if kind == KIND_LINK {
                    break;
                }
                if csn > after {
                    // a frame that does not follow the one before it: the log between them
                    // cannot be read any more
                    if csn != out.last().map_or(first_wanted, |l| l.0 + 1) {
                        return Ok(None);
                    }
                    out.push((csn, payload));
                }
            }
        }
        Ok(Some(out))
    }

    pub fn set_pool_budget(&self, bytes: usize) {
        self.pool.budget.store((bytes / PAGE).max(MIN_POOL_PAGES), Ordering::Relaxed);
        self.pool.shrink();
    }

    /// The shared pages worth writing again in a compaction: less than three quarters live,
    /// and with blobs that have died. A page that was never filled further gains nothing by
    /// it (the last pages a checkpoint closes; blobs of a size of which no more fit a page),
    /// and writing those again would only move the end of the file about, every time.
    ///
    /// How much was written to a page is recorded nowhere, so the pages are read: a shared
    /// page is filled from its start and zeros follow. A sample of them first, and all of
    /// them only if what has died in them is worth more than the free pages a compaction
    /// leaves in a file anyway.
    pub fn sparse_pages(&self) -> SparsePages {
        let (candidates, used, words) = {
            let g = self.inner.lock().unwrap();
            let candidates: Vec<(u32, usize)> = (1..g.pages).filter(|&p| g.used(p)).map(|p| (p, g.live[p as usize] as usize)).filter(|&(_, live)| live > 0 && live < SPARSE).collect();
            (candidates, g.used.iter().map(|w| w.count_ones()).sum::<u32>(), g.used.len())
        };
        // no more than a checkpoint leaves behind: nothing to gain
        if candidates.len() < 2 * OPEN_SLABS {
            return SparsePages::default();
        }
        let dead = |&(page, live): &(u32, usize)| -> usize {
            // a page that cannot be read stays where it is: whoever reads its blobs is told
            let Ok(buf) = self.page(page) else { return 0 };
            let written = buf.bytes().iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
            written.saturating_sub(live)
        };
        let step = candidates.len().div_ceil(SPARSE_SAMPLE);
        let (mut sampled, mut n) = (0usize, 0usize);
        for c in candidates.iter().step_by(step) {
            sampled += dead(c);
            n += 1;
        }
        let dead_pages = sampled as f64 / n as f64 * candidates.len() as f64 / PAGE as f64;
        if dead_pages < (2 * OPEN_SLABS) as f64 + used as f64 / 32.0 {
            return SparsePages::default();
        }
        let mut sparse = vec![0u64; words];
        let mut marked = 0;
        for c in &candidates {
            if dead(c) >= SPARSE_DEAD {
                sparse[(c.0 / 64) as usize] |= 1 << (c.0 % 64);
                marked += 1;
            }
        }
        if marked < 2 * OPEN_SLABS {
            sparse.clear();
        }
        SparsePages(sparse)
    }

    /// Whether a checkpoint finds room for its snapshot and its directory among the free
    /// pages before the end of the file. It writes them beside the ones before it, so where
    /// there is none the file gets longer by them.
    pub fn checkpoint_room(&self) -> bool {
        let g = self.inner.lock().unwrap();
        let snapshot = g.sb.snapshot.len.div_ceil(PAGE as u32).max(1);
        let directory = directory_pages_for(g.pages);
        let Some(at) = g.find_run(1, snapshot, g.pages) else { return false };
        g.find_run(at + snapshot, directory, g.pages).is_some() || g.find_run(1, directory, at).is_some()
    }

    /// The length of the file in bytes (it ends where its last page was written to, which
    /// need not be a whole page).
    pub fn file_len(&self) -> Result<u64> {
        self.io.len().map_err(|e| self.io_err(e))
    }

    /// Whether the file is an image in memory (`MemIo`).
    pub fn in_memory(&self) -> bool {
        self.io.in_memory()
    }

    /// Whether the file can be written (not one opened read-only).
    pub fn writable(&self) -> bool {
        self.io.writable()
    }

    /// Write the whole file, as it is now, to `out`; returns its length. The caller keeps
    /// every writer of the file away meanwhile (`Core::backup`): what lies between two
    /// commits is a file that opens as it was, as after a crash at that moment.
    pub fn copy_to(&self, out: &mut dyn std::io::Write) -> Result<u64> {
        let len = self.file_len()?;
        let mut buf = vec![0u8; (1 << 20).min(len as usize)];
        let mut at = 0u64;
        while at < len {
            let n = buf.len().min((len - at) as usize);
            self.read(at, &mut buf[..n])?;
            out.write_all(&buf[..n])?;
            at += n as u64;
        }
        Ok(len)
    }

    pub fn stats(&self) -> StoreStats {
        // pool before inner: `page` takes them in that order too
        let pool_pages = self.pool.inner.lock().unwrap().frames.len();
        let g = self.inner.lock().unwrap();
        let used_pages = g.used.iter().map(|w| w.count_ones()).sum::<u32>();
        StoreStats {
            pages: g.pages,
            used_pages,
            pool_pages,
            pool_budget_pages: self.pool.budget.load(Ordering::Relaxed),
            pool_hits: self.pool.hits.load(Ordering::Relaxed),
            pool_misses: self.pool.misses.load(Ordering::Relaxed),
            checkpoints: self.checkpoints.load(Ordering::Relaxed),
            wal_bytes_since_checkpoint: g.wal_since,
            checkpoint_seq: g.sb.seq,
        }
    }

    /// How the file's pages are used: (pages in the file, pages of the log, pages shared by
    /// small blobs, live bytes in those, pages used whole).
    pub fn usage(&self) -> (u64, u64, u64, u64, u64) {
        let g = self.inner.lock().unwrap();
        let (mut log, mut shared, mut live, mut whole) = (0u64, 0u64, 0u64, 0u64);
        for p in 1..g.pages {
            if !g.used(p) {
                continue;
            }
            match g.live[p as usize] as usize {
                0 => log += 1,
                PAGE => whole += 1,
                n => {
                    shared += 1;
                    live += n as u64;
                }
            }
        }
        (g.pages as u64, log, shared, live, whole)
    }

    /// Bytes held by the page pool (frames and their bookkeeping).
    pub fn pool_bytes(&self) -> usize {
        self.pool.inner.lock().unwrap().frames.len() * (PAGE + 64)
    }

    pub fn wal_bytes_since_checkpoint(&self) -> u64 {
        self.inner.lock().unwrap().wal_since
    }

    /// The pages a compaction frees by moving the log into a segment of one page: they
    /// count as free where it is asked whether a compaction is worth it.
    pub fn log_gain(&self) -> u32 {
        self.inner.lock().unwrap().log_gain()
    }

    /// A page through the pool, verified against its expected checksum when it has one.
    pub fn page(&self, page: u32) -> Result<PageBuf> {
        if let Some(p) = self.pool.lookup(page) {
            return Ok(p);
        }
        let buf = page_buf(|bytes| self.read(page as u64 * PAGE as u64, bytes))?;
        self.verify(page, &buf)?;
        Ok(self.pool.insert(page, buf))
    }

    fn verify(&self, page: u32, buf: &PageBuf) -> Result<()> {
        let expected = self.inner.lock().unwrap().crc.get(page as usize).copied().unwrap_or(0);
        if expected != 0 && crc32fast::hash(buf.bytes()) != expected {
            return Err(Error::Corrupt(format!("page {page}"), "checksum mismatch".into()));
        }
        Ok(())
    }

    /// Pages `first..first + n` (consecutive on disk) for a sequential reader: the ones not
    /// in the pool are read in one call and all are cached. Returns the first.
    pub fn page_run(&self, first: u32, n: u32) -> Result<PageBuf> {
        if n <= 1 {
            return self.page(first);
        }
        if let Some(p) = self.pool.lookup(first) {
            return Ok(p);
        }
        let mut bytes = vec![0u8; n as usize * PAGE];
        self.read(first as u64 * PAGE as u64, &mut bytes)?;
        let mut out = None;
        for i in 0..n {
            let page = first + i;
            if i > 0 && self.pool.lookup(page).is_some() {
                continue;
            }
            let chunk = &bytes[i as usize * PAGE..(i as usize + 1) * PAGE];
            let buf = page_buf(|b| {
                b.copy_from_slice(chunk);
                Ok(())
            })?;
            self.verify(page, &buf)?;
            let kept = self.pool.insert(page, buf);
            if i == 0 {
                out = Some(kept);
            }
        }
        Ok(out.expect("the first page is read"))
    }

    pub fn read_blob(&self, r: BlobRef) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(r.len as usize);
        self.read_blob_into(r, &mut out)?;
        Ok(out)
    }

    pub fn read_blob_into(&self, r: BlobRef, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        out.resize(r.len as usize, 0);
        self.read_blob_to(r, out)
    }

    /// Read the blob into `out`, which must be exactly its length.
    pub fn read_blob_to(&self, r: BlobRef, out: &mut [u8]) -> Result<()> {
        debug_assert_eq!(out.len(), r.len as usize);
        if r.len == 0 {
            return Ok(());
        }
        let (mut page, mut off, mut left) = (r.page, r.off as usize, r.len as usize);
        let mut pos = 0;
        while left > 0 {
            let p = self.page(page)?;
            let take = left.min(PAGE - off);
            out[pos..pos + take].copy_from_slice(&p.bytes()[off..off + take]);
            pos += take;
            left -= take;
            off = 0;
            page += 1;
        }
        if crc32fast::hash(out) != r.crc {
            return Err(Error::Corrupt(format!("blob at page {} offset {}", r.page, r.off), "checksum mismatch".into()));
        }
        Ok(())
    }

    /// Read `out.len()` bytes of the blob from its byte `off`, through the pool. The blob's
    /// own checksum covers all of it and is not checked here; each page read is checked when
    /// it carries a checksum, as every page of a blob written with `Checkpoint::blob_paged`
    /// does.
    pub fn read_blob_range(&self, r: BlobRef, off: usize, out: &mut [u8]) -> Result<()> {
        if off + out.len() > r.len as usize {
            return Err(Error::Corrupt(format!("blob at page {} offset {}", r.page, r.off), "a read past its end".into()));
        }
        let at = r.off as usize + off;
        let (mut page, mut in_page) = (r.page + (at / PAGE) as u32, at % PAGE);
        let mut pos = 0;
        while pos < out.len() {
            let p = self.page(page)?;
            let take = (out.len() - pos).min(PAGE - in_page);
            out[pos..pos + take].copy_from_slice(&p.bytes()[in_page..in_page + take]);
            pos += take;
            in_page = 0;
            page += 1;
        }
        Ok(())
    }

    fn frame(prev_crc: u32, kind: u8, csn: u64, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; FRAME_HDR + payload.len()];
        f[FRAME_HDR..].copy_from_slice(payload);
        Self::seal(&mut f, prev_crc, kind, csn);
        f
    }

    /// Write the header of a frame whose payload lies behind the `FRAME_HDR` bytes left for
    /// it. Returns the frame's checksum, which the next frame's continues.
    fn seal(f: &mut [u8], prev_crc: u32, kind: u8, csn: u64) -> u32 {
        let len = f.len() - FRAME_HDR;
        let crc = Self::frame_crc(prev_crc, kind, csn, &f[FRAME_HDR..]);
        f[..FRAME_HDR].fill(0);
        put_u32(f, 0, WAL_MAGIC);
        f[4] = kind;
        put_u32(f, 8, len as u32);
        put_u64(f, 12, csn);
        put_u32(f, 20, crc);
        crc
    }

    fn frame_crc(prev_crc: u32, kind: u8, csn: u64, payload: &[u8]) -> u32 {
        let mut h = crc32fast::Hasher::new();
        h.update(&prev_crc.to_le_bytes());
        h.update(&[kind]);
        h.update(&(payload.len() as u32).to_le_bytes());
        h.update(&csn.to_le_bytes());
        h.update(payload);
        h.finalize()
    }

    /// Append one commit to the log and make it durable: one frame, one sync.
    pub fn wal_append(&self, csn: u64, payload: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(FRAME_HDR + payload.len());
        frame.resize(FRAME_HDR, 0);
        frame.extend_from_slice(payload);
        self.wal_append_frame(csn, frame)
    }

    /// `wal_append` of a payload its caller wrote behind `WAL_FRAME_HEADER` bytes left for
    /// the frame's header: the frame is written from where it lies. (A commit used to be
    /// copied into its frame, a second time the size of everything it changed.)
    pub fn wal_append_frame(&self, csn: u64, mut frame: Vec<u8>) -> Result<()> {
        self.check_poison()?;
        assert!(frame.len() >= FRAME_HDR, "a log frame without room for its header");
        let need = frame.len();
        let (writes, since) = {
            let mut g = self.inner.lock().unwrap();
            if csn != g.tip + 1 {
                // the log is not where this commit was made: another process has appended
                // since, and this one has not read it (or a commit was made twice)
                return Err(Error::Storage(format!("commit {csn} would follow commit {} in the log", g.tip)));
            }
            let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
            let remaining = g.wal.seg_pages as usize * PAGE - g.wal.off as usize;
            if remaining < need + LINK_LEN {
                let n = next_segment(g.wal.seg_pages).max((need + LINK_LEN).div_ceil(PAGE) as u32);
                let seg = g.alloc(n);
                let mut link = Vec::with_capacity(8);
                link.extend_from_slice(&seg.to_le_bytes());
                link.extend_from_slice(&n.to_le_bytes());
                let f = Self::frame(g.wal.prev_crc, KIND_LINK, csn, &link);
                let crc = get_u32(&f, 20);
                writes.push((g.wal.page as u64 * PAGE as u64 + g.wal.off as u64, f));
                let done = (g.wal.page, g.wal.seg_pages);
                g.old_segments.push(done);
                let start = g.seg_start;
                g.retained.push(Stretch { page: done.0, pages: done.1, start });
                g.seg_start = Start { off: 0, prev: crc, csn };
                g.wal = WalPos { page: seg, off: 0, seg_pages: n, prev_crc: crc };
            }
            if g.wal.off == 0 {
                g.seg_start = Start { off: 0, prev: g.wal.prev_crc, csn };
            }
            let crc = Self::seal(&mut frame, g.wal.prev_crc, KIND_COMMIT, csn);
            writes.push((g.wal.page as u64 * PAGE as u64 + g.wal.off as u64, frame));
            g.wal.off += need as u32;
            g.wal.prev_crc = crc;
            g.wal_since += need as u64;
            g.tip = csn;
            (writes, g.wal_since)
        };
        for (off, data) in &writes {
            self.write(*off, data)?;
        }
        self.sync()?;
        let _ = since;
        Ok(())
    }

    /// Replay the log from the latest checkpoint, calling `f` for every intact commit in
    /// order, and position the log tail after the last one. Segments found along the way are
    /// marked used, and stay readable for replicas like the segments a session leaves
    /// behind: what is replayed here is what a replica of this file may still lack.
    /// Returns the number of commits replayed.
    pub fn wal_replay(&self, mut f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<usize> {
        let mut n = 0usize;
        self.follow(None, |csn, payload| {
            n += 1;
            f(csn, payload)
        })?;
        Ok(n)
    }

    /// Read the log on from where this store is (the checkpoint it opened, then the last
    /// commit it read or wrote), calling `f` for every commit in order, up to commit `upto`
    /// or, with None, to the end of the chain. A commit is the one after the last only if
    /// its frame continues the checksum chain and carries the next number.
    ///
    /// The log another process writes is read so, up to the commit it has published (it is
    /// durable then; what lies beyond may be a frame being written). `Broken`: the chain
    /// ends before `upto`. The segment this store was in has been freed by a checkpoint and
    /// taken again since, by the log or by another checkpoint: the commits after it are to
    /// be had from that checkpoint (`load_epoch`).
    pub fn follow(&self, upto: Option<u64>, f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<Followed> {
        let mut cur = {
            let g = self.inner.lock().unwrap();
            Cursor { wal: g.wal, start: g.seg_start, tip: g.tip, passed: Vec::new(), bytes: 0 }
        };
        let out = self.follow_from(&mut cur, upto, f);
        // what was read is in no checkpoint: it counts like what this session logs (as 0, a
        // database opened with a log and closed without a commit left the log to be
        // replayed by every open after it, and a compaction took the file for checkpointed)
        let mut g = self.inner.lock().unwrap();
        g.wal = cur.wal;
        g.seg_start = cur.start;
        g.tip = cur.tip;
        g.wal_since += cur.bytes;
        for s in cur.passed {
            g.old_segments.push((s.page, s.pages));
            g.retained.push(s);
        }
        out
    }

    /// `follow` from a place of the caller's own (a state being built from a newer
    /// checkpoint, while the one it replaces goes on from this store's place). The segments
    /// it finds are marked used here, as they are.
    ///
    /// A link is part of the log once a commit follows it. One that none follows was left by
    /// a process that did not live to write the commit (or the checkpoint that moved the
    /// log): the cursor stays before it and its segment stays free, so that the next commit
    /// is written over it by whichever process comes first. Were it followed, a process that
    /// read to the end of the chain would wait in that segment for a commit which another
    /// process, reading only what is published, writes in place of the link; and the
    /// segment, which no checkpoint knows, may be a page some checkpoint has taken since.
    pub fn follow_from(&self, cur: &mut Cursor, upto: Option<u64>, f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<Followed> {
        // where the cursor was before the first link no commit has followed yet, and the
        // segments such links name
        let mut before: Option<(WalPos, Start, usize)> = None;
        let mut named: Vec<(u32, u32)> = Vec::new();
        let out = self.follow_on(cur, upto, f, &mut before, &mut named);
        if let Some((wal, start, passed)) = before {
            cur.wal = wal;
            cur.start = start;
            cur.passed.truncate(passed);
        }
        out?;
        Ok(if upto.is_none_or(|u| cur.tip >= u) { Followed::Reached } else { Followed::Broken })
    }

    fn follow_on(&self, cur: &mut Cursor, upto: Option<u64>, mut f: impl FnMut(u64, &[u8]) -> Result<()>, before: &mut Option<(WalPos, Start, usize)>, named: &mut Vec<(u32, u32)>) -> Result<()> {
        let mut hdr = [0u8; FRAME_HDR];
        loop {
            if upto.is_some_and(|u| cur.tip >= u) {
                break;
            }
            let pos = cur.wal;
            let remaining = pos.seg_pages as usize * PAGE - pos.off as usize;
            if remaining < LINK_LEN {
                break;
            }
            let at = pos.page as u64 * PAGE as u64 + pos.off as u64;
            self.read(at, &mut hdr)?;
            let kind = hdr[4];
            let len = get_u32(&hdr, 8) as usize;
            let csn = get_u64(&hdr, 12);
            let crc = get_u32(&hdr, 20);
            if get_u32(&hdr, 0) != WAL_MAGIC || (kind != KIND_COMMIT && kind != KIND_LINK) || len > remaining - FRAME_HDR {
                break;
            }
            // a commit carries the next number; a link the number of the commit after it,
            // or, from a checkpoint that moved the log (`move_log`), of the one before it
            if csn != cur.tip + 1 && !(kind == KIND_LINK && csn == cur.tip) {
                break;
            }
            let mut payload = vec![0u8; len];
            self.read(at + FRAME_HDR as u64, &mut payload)?;
            if Self::frame_crc(pos.prev_crc, kind, csn, &payload) != crc {
                break;
            }
            if kind == KIND_LINK {
                if len != 8 {
                    break;
                }
                let (seg, pages) = (get_u32(&payload, 0), get_u32(&payload, 4));
                if seg == 0 || pages == 0 {
                    break;
                }
                if before.is_none() {
                    *before = Some((cur.wal, cur.start, cur.passed.len()));
                }
                named.push((seg, pages));
                cur.passed.push(Stretch { page: pos.page, pages: pos.seg_pages, start: cur.start });
                cur.wal = WalPos { page: seg, off: 0, seg_pages: pages, prev_crc: crc };
                cur.start = Start { off: 0, prev: crc, csn: cur.tip + 1 };
                continue;
            }
            // a commit: the links before it belong to the log, and their segments are in use
            if before.take().is_some() {
                let mut g = self.inner.lock().unwrap();
                for (seg, pages) in named.drain(..) {
                    g.grow_to(seg + pages);
                    for q in seg..seg + pages {
                        g.set_used(q, true);
                    }
                }
            }
            f(csn, &payload)?;
            cur.tip = csn;
            cur.wal.off += (FRAME_HDR + len) as u32;
            cur.wal.prev_crc = crc;
            cur.bytes += (FRAME_HDR + len) as u64;
        }
        Ok(())
    }

    /// Whether the log goes on after the last commit this store has read or written: a
    /// frame that continues the chain with the next commit (after a link, perhaps).
    pub fn more_after_tip(&self) -> Result<bool> {
        let mut cur = {
            let g = self.inner.lock().unwrap();
            Cursor { wal: g.wal, start: g.seg_start, tip: g.tip, passed: Vec::new(), bytes: 0 }
        };
        let next = cur.tip + 1;
        Ok(self.follow_from(&mut cur, Some(next), |_, _| Ok(()))? == Followed::Reached)
    }

    /// The csn of the last commit this store has read or written.
    pub fn tip(&self) -> u64 {
        self.inner.lock().unwrap().tip
    }

    /// The sequence number of the checkpoint this store reads (its epoch).
    pub fn epoch(&self) -> u64 {
        self.inner.lock().unwrap().sb.seq
    }

    /// The superblock of the checkpoint this store reads.
    pub fn superblock(&self) -> Superblock {
        self.inner.lock().unwrap().sb
    }

    /// The superblocks in the file now, intact ones only.
    pub fn superblocks(&self) -> Result<Vec<Superblock>> {
        let mut sbs = [0u8; 2 * BLOCK];
        self.read(BLOCK as u64, &mut sbs)?;
        Ok([Superblock::decode(&sbs[..BLOCK], &self.uuid), Superblock::decode(&sbs[BLOCK..], &self.uuid)].into_iter().flatten().collect())
    }

    /// The superblock of checkpoint `seq`, if it is intact in the file (the next but one
    /// checkpoint writes over it).
    pub fn superblock_at(&self, seq: u64) -> Result<Option<Superblock>> {
        let mut b = [0u8; BLOCK];
        self.read((1 + seq % 2) * BLOCK as u64, &mut b)?;
        Ok(Superblock::decode(&b, &self.uuid).filter(|sb| sb.seq == seq))
    }

    /// The directory of checkpoint `sb` (another process's, perhaps), read past the pool.
    pub fn read_directory(&self, sb: &Superblock) -> Result<Directory> {
        Directory::parse(&self.read_blob_direct(sb.directory)?)
    }

    /// While a state is built from a newer checkpoint and the one it replaces still reads
    /// the checkpoint before: the newer one's pages are checked against their checksums as
    /// well. A page in use in both holds the same in both (nobody writes over a page while
    /// a process pins a checkpoint that uses it), and a page of one only is read only by the
    /// state of that one.
    pub fn merge_epoch(&self, d: &Directory) {
        let mut g = self.inner.lock().unwrap();
        g.grow_to(d.pages);
        for p in 0..d.pages {
            if d.used[(p / 64) as usize] >> (p % 64) & 1 == 1 {
                g.crc[p as usize] = d.crc[p as usize];
            }
        }
    }

    /// Read from checkpoint `sb` on, from the place `cur` in the log after it: the state
    /// built from it replaces the one before (see `merge_epoch`).
    ///
    /// `kept`: the completed segments the processes keep for replicas (the checkpoint shows
    /// them free); those of them this store had found stay readable here.
    pub fn install_epoch(&self, sb: Superblock, d: Directory, mut cur: Cursor, kept: &[(u32, u32)]) {
        let mut g = self.inner.lock().unwrap();
        let still: Vec<Stretch> = g.retained.iter().filter(|s| kept.contains(&(s.page, s.pages))).copied().collect();
        // a segment this store has read from an earlier frame than the checkpoint's place
        // in it stays readable from there (for replicas); were it taken again meanwhile,
        // its frames would not continue the chain, and nothing is handed out from it
        let known: Vec<Stretch> = g.retained.iter().copied().chain([Stretch { page: g.wal.page, pages: g.wal.seg_pages, start: g.seg_start }]).collect();
        let earlier = |page: u32, pages: u32, start: Start| known.iter().find(|k| k.page == page && k.pages == pages && k.start.csn < start.csn).map_or(start, |k| k.start);
        for s in &mut cur.passed {
            s.start = earlier(s.page, s.pages, s.start);
        }
        cur.start = earlier(cur.wal.page, cur.wal.seg_pages, cur.start);
        g.install(d);
        for &(page, n) in kept {
            g.grow_to(page + n);
            for q in page..page + n {
                g.set_used(q, true);
            }
        }
        // the segments the log has gone on in since the checkpoint
        for s in cur.passed.iter().map(|s| (s.page, s.pages)).chain([(cur.wal.page, cur.wal.seg_pages)]) {
            g.grow_to(s.0 + s.1);
            for q in s.0..s.0 + s.1 {
                g.set_used(q, true);
            }
        }
        g.sb = sb;
        g.wal = cur.wal;
        g.seg_start = cur.start;
        g.tip = cur.tip;
        g.wal_since = cur.bytes;
        g.old_segments = cur.passed.iter().map(|s| (s.page, s.pages)).collect();
        g.retained = still;
        g.retained.extend(cur.passed);
        g.excluded.clear();
        g.excluded_for = None;
    }

    /// `install_epoch` from the checkpoint's own place in the log.
    pub fn load_epoch(&self, sb: Superblock) -> Result<()> {
        let d = self.read_directory(&sb)?;
        self.install_epoch(sb, d, Cursor::at(&sb), &[]);
        Ok(())
    }

    /// The pages in use in a checkpoint's directory, one bit per page: what another process
    /// that pinned that checkpoint may read. Read past the pool: the directory is another
    /// epoch's.
    pub fn directory_used(&self, dir: BlobRef) -> Result<Vec<u64>> {
        let b = self.read_blob_direct(dir)?;
        let corrupt = || Error::Corrupt("page directory".into(), "truncated".into());
        if b.len() < 4 {
            return Err(corrupt());
        }
        let pages = get_u32(&b, 0) as usize;
        let words = pages.div_ceil(64);
        if b.len() != 4 + words * 8 + pages * 8 {
            return Err(corrupt());
        }
        Ok((0..words).map(|i| get_u64(&b, 4 + i * 8)).collect())
    }

    /// No allocation takes these pages (one bit per page) until the next call: other
    /// processes read them. `key` says what they were worked out for (`excluded_for`).
    pub fn set_excluded(&self, mut bits: Vec<u64>, key: Option<(u64, u64)>) {
        let mut g = self.inner.lock().unwrap();
        g.excluded_for = key;
        while bits.last() == Some(&0) {
            bits.pop();
        }
        // the file is not to grow into them either
        if let Some(last) = (0..bits.len() * 64).rev().find(|&p| bits[p / 64] >> (p % 64) & 1 == 1) {
            g.grow_to(last as u32 + 1);
        }
        g.excluded = bits;
    }

    /// What the pages excluded now were worked out for; None after a re-base.
    pub fn excluded_for(&self) -> Option<(u64, u64)> {
        self.inner.lock().unwrap().excluded_for
    }

    /// Drop from the pool what the checkpoint this store reads has no use for: after a
    /// re-base, once no state of the checkpoint before reads its pages any more, which
    /// other processes may then write over.
    pub fn sweep_pool(&self) {
        let used: Vec<u64> = self.inner.lock().unwrap().used.clone();
        let in_use = |p: u32| used.get((p / 64) as usize).is_some_and(|w| w >> (p % 64) & 1 == 1);
        let mut g = self.pool.inner.lock().unwrap();
        let gone: Vec<u32> = g.map.keys().copied().filter(|&p| !in_use(p)).collect();
        for p in gone {
            if let Some(i) = g.map.remove(&p) {
                g.frames[i].referenced = false;
                g.frames[i].page = u32::MAX;
            }
        }
    }

    /// Drop everything from the pool: the checkpoint its pages came from may be another
    /// process's to write over now.
    pub fn clear_pool(&self) {
        let mut g = self.pool.inner.lock().unwrap();
        g.map.clear();
        g.frames.clear();
        g.hand = 0;
    }

    /// Make everything written durable: a commit or a checkpoint that a process wrote and
    /// did not live to publish is published by the next one, after this.
    pub fn sync_now(&self) -> Result<()> {
        self.sync()
    }

    /// A blob read from the file itself, not through the pool, and checked.
    fn read_blob_direct(&self, r: BlobRef) -> Result<Vec<u8>> {
        let mut out = vec![0u8; r.len as usize];
        self.read(r.page as u64 * PAGE as u64 + r.off as u64, &mut out)?;
        if crc32fast::hash(&out) != r.crc {
            return Err(Error::Corrupt(format!("blob at page {} offset {}", r.page, r.off), "checksum mismatch".into()));
        }
        Ok(out)
    }

    /// Start a checkpoint: pages and blobs written through it become visible to future opens
    /// once `finish` succeeds.
    pub fn checkpoint(&self) -> Checkpoint<'_> {
        Checkpoint { store: self, slabs: Vec::new(), own_slabs: Default::default(), allocated: Vec::new(), crc_updates: Vec::new(), live_updates: Vec::new(), frees: Vec::new(), cut: None, end: 0, leave: false, hint: [1; HINTS], sparse: Vec::new(), moved: 0, stuck: 0, log_seg: None }
    }

    /// Start a checkpoint that also moves what lies at the end of the file into the free
    /// pages before it: every owner of pages and blobs is asked where they should live
    /// (`Checkpoint::settle_page`, `settle_blob`) and gets a lower copy for what lies at or
    /// above the page where the file could end. After `finish` and `release` the end of the
    /// file is free, and `truncate_tail` gives it back.
    ///
    /// One such checkpoint cannot use the pages it frees itself, and what takes several pages
    /// in a row (a blob too large to share a page) may find no room among single free
    /// pages: `stuck` is what the checkpoint before this one could not bring below the end
    /// the file could have (`Released::stuck`; 0 for the first). This one aims lower by as
    /// much for single pages and small blobs, which makes the room in one piece before that
    /// end. What takes several pages is measured by the end itself, and by its last page:
    /// where all of it lies before that end, it is where it may be.
    ///
    /// The log needs no such room. It goes on in a segment of one page
    /// (`FIRST_SEGMENT_PAGES`), for which any free page before that end will do, and the
    /// segment it leaves comes free with this checkpoint, whatever its length, so that the
    /// end the file could have is lower by as much. It moves out of every segment that is
    /// longer than that, wherever it lies, and out of one that reaches beyond that end.
    /// (The first builds with `VACUUM` moved it into a segment of a megabyte like the one
    /// it was in, and only where its first page lay at or beyond that end. A log that had
    /// gone on in a new segment at the end of the file, as it does after every megabyte
    /// written, lay across that end more often than not, with no 64 free pages in a row
    /// before it: `VACUUM` left about a megabyte of free pages in such a file, and said 0
    /// every time it was asked again.)
    ///
    /// `leave`: the compactions before this one made no room for what is stuck. It stays
    /// where it is now, and nothing is kept free for it.
    ///
    /// `max_pages`: move at most about so many pages, the last ones of the file.
    ///
    /// `sparse`: shared pages whose small blobs are written again as well, so that the pages
    /// come free (`sparse_pages`; `SparsePages::default()` for none).
    pub fn compaction(&self, max_pages: Option<u32>, stuck: u32, leave: bool, sparse: SparsePages) -> Checkpoint<'_> {
        let g = self.inner.lock().unwrap();
        let (moves, below, end) = g.log_plan();
        let mut cut = end.saturating_sub(stuck).max(1);
        if let Some(max) = max_pages {
            // the page above which that many are in use
            let (mut p, mut above) = (g.pages, 0u32);
            while p > cut && above < max {
                p -= 1;
                above += g.used(p) as u32;
            }
            cut = p;
        }
        let end = end.max(cut);
        let sparse = sparse.0;
        drop(g);
        let mut cp = Checkpoint { store: self, slabs: Vec::new(), own_slabs: Default::default(), allocated: Vec::new(), crc_updates: Vec::new(), live_updates: Vec::new(), frees: Vec::new(), cut: Some(cut), end, leave, hint: [1; HINTS], sparse, moved: 0, stuck: 0, log_seg: None };
        if moves {
            // its place first, before what moves down has taken the pages (see `move_log`)
            cp.log_seg = cp.take_low(FIRST_SEGMENT_PAGES, below).map(|page| (page, FIRST_SEGMENT_PAGES));
        }
        cp
    }

    /// Whether a compaction that is given this `stuck` finds anything to do: the log to
    /// move, or a page in use at or beyond the line it draws. One that finds nothing still
    /// writes a snapshot and a directory beside the ones before it, and where the free
    /// pages are few the file is longer by them afterwards.
    pub fn compaction_due(&self, stuck: u32) -> bool {
        let g = self.inner.lock().unwrap();
        let (moves, _, end) = g.log_plan();
        let cut = end.saturating_sub(stuck).max(1);
        moves || (cut..g.pages).rev().any(|p| g.used(p))
    }

    /// After a compaction: the log kept for replicas goes down as well, each segment into the
    /// lowest free pages that take it, or down over the free pages right below it. Nothing
    /// in the file refers to that log (a directory shows its pages free, and an open keeps
    /// none of it), so it is copied and its old place given up at once, and a power loss
    /// in between loses nothing that was not lost with the session anyway.
    pub fn pack_kept_log(&self) -> Result<()> {
        self.check_poison()?;
        let mut order: Vec<usize> = (0..self.inner.lock().unwrap().retained.len()).collect();
        order.sort_by_key(|&i| self.inner.lock().unwrap().retained[i].page);
        for i in order {
            let (page, n, to) = {
                let g = self.inner.lock().unwrap();
                let (page, n) = (g.retained[i].page, g.retained[i].pages);
                let to = g.find_run(1, n, page).unwrap_or_else(|| {
                    let mut p = page;
                    while p > 1 && !g.busy(p - 1) {
                        p -= 1;
                    }
                    p
                });
                (page, n, to)
            };
            if to == page {
                continue;
            }
            let mut bytes = vec![0u8; n as usize * PAGE];
            self.read(page as u64 * PAGE as u64, &mut bytes)?;
            self.write(to as u64 * PAGE as u64, &bytes)?;
            let mut g = self.inner.lock().unwrap();
            for q in page..page + n {
                g.set_used(q, false);
            }
            for q in to..to + n {
                g.set_used(q, true);
            }
            g.retained[i].page = to;
            g.cursor = g.cursor.min(to + n);
        }
        Ok(())
    }

    /// Cut the free pages at the end of the file off. Returns how many pages went.
    pub fn truncate_tail(&self) -> Result<u32> {
        self.check_poison()?;
        let (last, gone) = {
            let mut g = self.inner.lock().unwrap();
            let mut last = g.pages;
            // (not below a page another process still reads)
            while last > 1 && !g.busy(last - 1) {
                last -= 1;
            }
            let gone = g.pages - last;
            if gone > 0 {
                g.pages = last;
                g.used.truncate((last as usize).div_ceil(64));
                g.excluded.truncate((last as usize).div_ceil(64));
                g.crc.truncate(last as usize);
                g.live.truncate(last as usize);
                g.cursor = g.cursor.min(last);
            }
            (last, gone)
        };
        let len = last as u64 * PAGE as u64;
        // (the file can also be shorter than its pages: a log segment at the end is used as a
        // whole and written as far as the log has come)
        if self.io.len().map_err(|e| self.io_err(e))? > len {
            self.io.truncate(len).map_err(|e| self.io_err(e))?;
        }
        Ok(gone)
    }

    /// Write the directory and the superblock for a new checkpoint. `frees` are pages the
    /// checkpoint releases; they are shown free in the directory but stay used in memory
    /// until `release`.
    fn write_checkpoint(&self, snapshot: BlobRef, csn: u64, frees: &[(u32, u32)], trim: bool) -> Result<Superblock> {
        let (sb, slot) = {
            let mut g = self.inner.lock().unwrap();
            // the directory's own pages must show as used in it: allocate until the size settles
            let mut n = directory_pages_for(g.pages);
            let dir_page = loop {
                let p = g.alloc(n);
                let need = directory_pages_for(g.pages);
                if need <= n {
                    break p;
                }
                g.free(p, n);
                n = need;
            };
            for q in dir_page..dir_page + n {
                g.crc[q as usize] = 0;
                g.live[q as usize] = PAGE as u32;
            }
            let (bytes, pages) = loop {
                let (bytes, pages) = g.directory_bytes(frees, trim);
                // a directory cut at the last page in use takes fewer pages than were set
                // aside: the next checkpoint frees as many as its length says
                let need = (bytes.len().div_ceil(PAGE) as u32).max(1);
                if need >= n {
                    break (bytes, pages);
                }
                g.free(dir_page + need, n - need);
                n = need;
            };
            let dir_ref = BlobRef { page: dir_page, off: 0, len: bytes.len() as u32, crc: crc32fast::hash(&bytes) };
            let seq = g.sb.seq + 1;
            let sb = Superblock { seq, csn, snapshot, directory: dir_ref, wal: g.wal, pages };
            drop(g);
            self.write(dir_page as u64 * PAGE as u64, &bytes)?;
            (sb, 1 + (seq % 2) as u64)
        };
        self.sync()?;
        self.write(slot * BLOCK as u64, &sb.encode(&self.uuid))?;
        self.sync()?;
        self.checkpoints.fetch_add(1, Ordering::Relaxed);
        Ok(sb)
    }

    /// Release the pages a finished checkpoint freed. Call once no reader can still hold a
    /// reference to them.
    pub fn release(&self, released: Released) {
        let mut g = self.inner.lock().unwrap();
        for (page, n) in released.frees {
            g.free(page, n);
            for q in page..page + n {
                self.pool.invalidate(q);
            }
        }
    }
}

/// How far `Store::follow` got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Followed {
    /// To the commit asked for, or to the end of the chain.
    Reached,
    /// The chain ends before the commit asked for.
    Broken,
}

/// Shared pages a compaction empties by writing their blobs again (`Store::sparse_pages`).
#[derive(Default)]
pub struct SparsePages(Vec<u64>);

impl SparsePages {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Pages freed by a checkpoint, to hand back with `Store::release`.
#[must_use]
pub struct Released {
    /// Pages and small blobs a compaction moved, the log's among them.
    moved: u64,
    stuck: u32,
    frees: Vec<(u32, u32)>,
}

impl Released {
    /// Pages and small blobs the checkpoint moved (a compaction; 0 otherwise).
    pub fn moved(&self) -> u64 {
        self.moved
    }

    /// Pages of what a compaction could not bring below the end it aimed at, for want of
    /// free pages in a row; for the next `Store::compaction`.
    pub fn stuck(&self) -> u32 {
        self.stuck
    }
}

pub struct Checkpoint<'a> {
    store: &'a Store,
    /// The shared pages being filled: the page and its bytes so far.
    slabs: Vec<(u32, Vec<u8>)>,
    /// The shared pages this checkpoint has opened, each with the bytes of the blobs it
    /// wrote there and gave back again (`release_blob`): what such a page holds alive is
    /// known when the checkpoint ends, less these.
    own_slabs: std::collections::HashMap<u32, u32>,
    allocated: Vec<(u32, u32)>,
    crc_updates: Vec<(u32, u32)>,
    live_updates: Vec<(u32, u32)>,
    frees: Vec<(u32, u32)>,
    /// A compaction: what lies at or above this page is to move below it.
    cut: Option<u32>,
    /// A compaction: the page the file could end before. `cut` is lower by what the
    /// compaction before this one found no room for (see `Store::compaction`).
    end: u32,
    /// A compaction that leaves what is stuck where it is (see `Store::compaction`).
    leave: bool,
    /// While compacting: no run of `k` or more free pages starts before page `hint[k]` (the
    /// last entry stands for every longer run as well). Pages are only taken while a
    /// checkpoint runs, so what was not there is not there later.
    hint: [u32; HINTS],
    /// A compaction that repacks: one bit per page, set for the shared pages that are to go.
    sparse: Vec<u64>,
    /// Pages and small blobs moved so far.
    moved: u64,
    /// Pages of what found no room below `cut`.
    stuck: u32,
    /// While compacting: the segment set aside for the log to go on in, and its pages.
    log_seg: Option<(u32, u32)>,
}

impl Checkpoint<'_> {
    fn alloc(&mut self, n: u32) -> u32 {
        if self.cut.is_some() {
            // the lowest pages first: what is written anyway fills the holes too
            if let Some(p) = self.take_low(n, u32::MAX) {
                return p;
            }
            let p = self.store.inner.lock().unwrap().grow(n);
            self.allocated.push((p, n));
            return p;
        }
        let p = self.store.inner.lock().unwrap().alloc(n);
        self.allocated.push((p, n));
        p
    }

    /// The lowest run of `n` free pages below page `below`, taken.
    fn take_low(&mut self, n: u32, below: u32) -> Option<u32> {
        let mut g = self.store.inner.lock().unwrap();
        let k = (n as usize).min(HINTS - 1);
        match g.find_run(self.hint[k], n, below) {
            Some(p) => {
                for q in p..p + n {
                    g.set_used(q, true);
                }
                if n as usize <= k {
                    // no run this long before the one found, and so none that is longer
                    for h in &mut self.hint[k..] {
                        *h = (*h).max(p);
                    }
                }
                drop(g);
                self.allocated.push((p, n));
                Some(p)
            }
            None => {
                // a run of this length or more that starts where one of `n` would end
                // below `below` holds one: there is none
                let none_before = g.pages.min(below).saturating_sub(n - 1);
                if n as usize <= k {
                    for h in &mut self.hint[k..] {
                        *h = (*h).max(none_before);
                    }
                }
                None
            }
        }
    }

    /// Whether a free page lies below page `below`.
    fn has_low(&mut self, below: u32) -> bool {
        let g = self.store.inner.lock().unwrap();
        match g.find_run(self.hint[1], 1, below) {
            Some(p) => {
                for h in &mut self.hint[1..] {
                    *h = (*h).max(p);
                }
                true
            }
            None => {
                let none_before = g.pages.min(below);
                for h in &mut self.hint[1..] {
                    *h = (*h).max(none_before);
                }
                false
            }
        }
    }

    fn sparse(&self, page: u32) -> bool {
        self.sparse.get((page / 64) as usize).is_some_and(|w| w >> (page % 64) & 1 == 1)
    }

    /// This checkpoint moves the end of the file down: owners pass what they hold through
    /// `settle_page` and `settle_blob`.
    pub fn compacting(&self) -> bool {
        self.cut.is_some()
    }

    /// While compacting: the blob is one `settle_blob` would write again (it lies where the
    /// file is to end, or in a shared page that is mostly dead). Not one that this checkpoint
    /// wrote into a shared page itself: it lies where this checkpoint found room, and its
    /// page may not be in the file yet. (Until this was said, a compaction that had
    /// something of its own to write first, which is the case when the file was opened with
    /// a log and nothing was committed since, read such a blob back from the file and
    /// reported a checksum that did not match.)
    pub fn unsettled(&self, r: BlobRef) -> bool {
        self.cut.is_some_and(|cut| !r.is_none() && !(r.pages() == 0 && self.own_slabs.contains_key(&r.page)) && (r.page >= cut || r.page + r.pages() > self.end || (r.pages() == 0 && self.sparse(r.page))))
    }

    /// Where a page written by an earlier checkpoint lives from now on: where it is, or,
    /// while compacting and when it lies at the end of the file, in a copy made lower down
    /// (the old page is released with this checkpoint).
    pub fn settle_page(&mut self, page: u32) -> Result<u32> {
        let Some(cut) = self.cut else { return Ok(page) };
        if page < cut {
            return Ok(page);
        }
        // below the end the file is to have, or, when everything there is taken (by what
        // could not move, or by what this checkpoint wrote), lower than it is
        let Some(to) = self.take_low(1, cut).or_else(|| self.take_low(1, page)) else { return Ok(page) };
        let buf = self.store.page(page)?;
        let (crc, live) = {
            let g = self.store.inner.lock().unwrap();
            (g.crc[page as usize], g.live[page as usize])
        };
        self.store.write(to as u64 * PAGE as u64, buf.bytes())?;
        self.crc_updates.push((to, crc));
        self.live_updates.push((to, live));
        self.frees.push((page, 1));
        self.moved += 1;
        Ok(to)
    }

    /// The same for a blob. A small one is written again into a shared page; a large one is
    /// copied page for page, below the end the file is to have, or, where the free pages
    /// there are not enough in a row, as low as it goes (see `Store::compaction`).
    pub fn settle_blob(&mut self, r: BlobRef) -> Result<BlobRef> {
        let Some(cut) = self.cut else { return Ok(r) };
        if !self.unsettled(r) {
            return Ok(r);
        }
        let n = r.pages();
        if n == 0 {
            // out of a page that is to go it is written wherever there is a page (that one
            // comes free); from the end of the file only into room before it
            if !self.sparse(r.page) && !self.slabs.iter().any(|s| s.1.len() + r.len as usize <= PAGE) && !self.has_low(r.page) {
                return Ok(r);
            }
            let data = self.store.read_blob(r)?;
            let new = self.blob(&data)?;
            self.release_blob(r);
            self.moved += 1;
            return Ok(new);
        }
        // from beyond the end the file could have, or reaching beyond it: anywhere before
        // that end. From the pages before it that are to come free for what is stuck: lower
        // than those, or not at all
        let to = if r.page + n > self.end { self.take_low(n, self.end) } else { self.take_low(n, cut) };
        let to = match to {
            Some(to) => to,
            None if r.page < self.end => return Ok(r),
            None => {
                if !self.leave {
                    self.stuck += n;
                }
                match self.take_low(n, r.page) {
                    Some(to) => to,
                    None => return Ok(r),
                }
            }
        };
        let mut bytes = vec![0u8; n as usize * PAGE];
        self.store.read(r.page as u64 * PAGE as u64, &mut bytes)?;
        if crc32fast::hash(&bytes[..r.len as usize]) != r.crc {
            return Err(Error::Corrupt(format!("blob at page {} offset {}", r.page, r.off), "checksum mismatch".into()));
        }
        self.store.write(to as u64 * PAGE as u64, &bytes)?;
        {
            let g = self.store.inner.lock().unwrap();
            for i in 0..n {
                // the pages of a blob read in pieces carry their own checksums
                self.crc_updates.push((to + i, g.crc[(r.page + i) as usize]));
                self.live_updates.push((to + i, PAGE as u32));
            }
        }
        self.frees.push((r.page, n));
        self.moved += n as u64;
        Ok(BlobRef { page: to, ..r })
    }

    /// Write one full page; returns its number.
    pub fn page(&mut self, data: &[u8]) -> Result<u32> {
        assert_eq!(data.len(), PAGE);
        let p = self.alloc(1);
        self.store.write(p as u64 * PAGE as u64, data)?;
        self.crc_updates.push((p, crc32fast::hash(data)));
        self.live_updates.push((p, PAGE as u32));
        Ok(p)
    }

    /// Write a blob: small ones share pages, large ones get their own.
    pub fn blob(&mut self, data: &[u8]) -> Result<BlobRef> {
        let crc = crc32fast::hash(data);
        if data.is_empty() {
            return Ok(BlobRef::NONE);
        }
        if data.len() > SLAB_LIMIT {
            let n = data.len().div_ceil(PAGE) as u32;
            let p = self.alloc(n);
            self.store.write(p as u64 * PAGE as u64, data)?;
            for q in p..p + n {
                self.live_updates.push((q, PAGE as u32));
            }
            return Ok(BlobRef { page: p, off: 0, len: data.len() as u32, crc });
        }
        // the open page with the least room that still takes it
        let fits = (0..self.slabs.len()).filter(|&i| self.slabs[i].1.len() + data.len() <= PAGE).max_by_key(|&i| self.slabs[i].1.len());
        let i = match fits {
            Some(i) => i,
            None => {
                if self.slabs.len() == OPEN_SLABS {
                    // the fullest one makes room
                    let fullest = (0..self.slabs.len()).max_by_key(|&i| self.slabs[i].1.len()).unwrap();
                    self.flush_slab(fullest)?;
                }
                let page = self.alloc(1);
                self.slabs.push((page, Vec::with_capacity(PAGE)));
                self.own_slabs.insert(page, 0);
                self.slabs.len() - 1
            }
        };
        let (page, bytes) = &mut self.slabs[i];
        let r = BlobRef { page: *page, off: bytes.len() as u32, len: data.len() as u32, crc };
        bytes.extend_from_slice(data);
        if bytes.len() > SLAB_FULL {
            self.flush_slab(i)?;
        }
        Ok(r)
    }

    /// Write a blob that will be read in pieces (`Store::read_blob_range`): like `blob`, but
    /// a large one is padded to whole pages and every page gets its checksum, so each piece
    /// is verified when it is read.
    pub fn blob_paged(&mut self, data: &[u8]) -> Result<BlobRef> {
        if data.len() <= SLAB_LIMIT {
            return self.blob(data);
        }
        let n = data.len().div_ceil(PAGE) as u32;
        let p = self.alloc(n);
        let mut padded = data.to_vec();
        padded.resize(n as usize * PAGE, 0);
        self.store.write(p as u64 * PAGE as u64, &padded)?;
        for (i, page) in padded.chunks_exact(PAGE).enumerate() {
            self.crc_updates.push((p + i as u32, crc32fast::hash(page)));
            self.live_updates.push((p + i as u32, PAGE as u32));
        }
        Ok(BlobRef { page: p, off: 0, len: data.len() as u32, crc: crc32fast::hash(data) })
    }

    /// Write the shared pages that still take small blobs, so that the blobs this checkpoint
    /// has written so far can be read: for whoever converts one part of the file from what
    /// another has become. They are closed with it, full or not.
    pub fn close_slabs(&mut self) -> Result<()> {
        while !self.slabs.is_empty() {
            self.flush_slab(self.slabs.len() - 1)?;
        }
        Ok(())
    }

    /// Write one of the open shared pages to the file and close it.
    fn flush_slab(&mut self, i: usize) -> Result<()> {
        let (p, mut bytes) = self.slabs.swap_remove(i);
        let live = bytes.len() as u32;
        bytes.resize(PAGE, 0);
        self.store.write(p as u64 * PAGE as u64, &bytes)?;
        self.crc_updates.push((p, crc32fast::hash(&bytes)));
        self.live_updates.push((p, live));
        Ok(())
    }

    /// Give back the pages of a blob; a shared page is freed once nothing in it is live. The
    /// blob may be one this checkpoint wrote itself (who writes a thing again within one
    /// checkpoint, and then once more, gives back what it wrote the first time): its page
    /// is counted when the checkpoint ends. (Counted at once, such a page had nothing alive
    /// yet, was taken for empty and freed with every other blob in it.)
    pub fn release_blob(&mut self, r: BlobRef) {
        if r.is_none() {
            return;
        }
        let n = r.pages();
        if n > 0 {
            self.frees.push((r.page, n));
        } else if let Some(dead) = self.own_slabs.get_mut(&r.page) {
            *dead += r.len;
        } else {
            let mut g = self.store.inner.lock().unwrap();
            let live = &mut g.live[r.page as usize];
            *live = live.saturating_sub(r.len);
            if *live == 0 {
                self.frees.push((r.page, 1));
            }
        }
    }

    /// Give back whole pages written by an earlier checkpoint.
    pub fn release_pages(&mut self, page: u32, n: u32) {
        self.frees.push((page, n));
    }

    /// Write the snapshot, the directory and the superblock, in that order, each synced. On
    /// success the checkpoint is the one future opens see.
    pub fn finish(mut self, snapshot: &[u8], csn: u64) -> Result<Released> {
        let snap = self.blob(snapshot)?;
        while !self.slabs.is_empty() {
            self.flush_slab(0)?;
        }
        // what this checkpoint wrote into its shared pages and gave back again
        if self.own_slabs.values().any(|dead| *dead > 0) {
            for (page, live) in &mut self.live_updates {
                let dead = self.own_slabs.get(page).copied().unwrap_or(0);
                if dead > 0 {
                    *live = live.saturating_sub(dead);
                    if *live == 0 {
                        self.frees.push((*page, 1));
                    }
                }
            }
        }
        {
            let mut g = self.store.inner.lock().unwrap();
            for &(p, crc) in &self.crc_updates {
                g.crc[p as usize] = crc;
            }
            for &(p, live) in &self.live_updates {
                g.live[p as usize] = live;
            }
            // the previous snapshot and directory go with this checkpoint
            let old = g.sb;
            drop(g);
            if !old.snapshot.is_none() {
                self.release_blob(old.snapshot);
            }
            if !old.directory.is_none() {
                self.frees.push((old.directory.page, old.directory.pages().max(1)));
            }
        }
        self.move_log(csn)?;
        // log segments the tail has moved past are replayed no more; the newest ones within
        // the retention stay readable for replicas (in this session only: the directory
        // shows them free, so a reopen starts without them)
        {
            let mut g = self.store.inner.lock().unwrap();
            if self.cut.is_some() {
                // the directory goes low as well
                g.cursor = self.hint[1].max(1);
            }
            let old_segments = std::mem::take(&mut g.old_segments);
            self.frees.extend(old_segments);
            let mut kept = 0u64;
            let mut keep = 0usize;
            for s in g.retained.iter().rev() {
                let bytes = s.pages as u64 * PAGE as u64;
                if kept + bytes > g.retain_bytes {
                    break;
                }
                kept += bytes;
                keep += 1;
            }
            // what is kept no longer goes, also where an earlier checkpoint kept it (until
            // 0.13.0 such a segment stayed in use for good: 1 MiB of file a segment)
            let drop_n = g.retained.len() - keep;
            let dropped: Vec<(u32, u32)> = g.retained.drain(..drop_n).map(|s| (s.page, s.pages)).collect();
            for d in dropped {
                if !self.frees.contains(&d) {
                    self.frees.push(d);
                }
            }
            let still: std::collections::HashSet<u32> = g.retained.iter().map(|s| s.page).collect();
            self.frees.retain(|f| !still.contains(&f.0));
        }
        let frees = std::mem::take(&mut self.frees);
        // the directory shows the kept segments free: an open keeps none of them
        let mut in_directory = frees.clone();
        in_directory.extend(self.store.inner.lock().unwrap().retained.iter().map(|s| (s.page, s.pages)));
        let sb = self.store.write_checkpoint(snap, csn, &in_directory, self.cut.is_some())?;
        let mut g = self.store.inner.lock().unwrap();
        g.sb = sb;
        g.wal_since = 0;
        Ok(Released { moved: self.moved, stuck: self.stuck, frees })
    }

    /// The log goes on in a new segment where the one it is in should not stay: a segment
    /// made for one large commit (it would be kept, at its size, until the log leaves it),
    /// or, while compacting, whichever `Store::compaction` set a new one aside for. The
    /// checkpoint starts the replay at the new segment; the old one is freed with it like
    /// any segment the log has left.
    fn move_log(&mut self, csn: u64) -> Result<()> {
        let (at, large) = {
            let g = self.store.inner.lock().unwrap();
            (g.wal, g.wal.seg_pages > SEGMENT_PAGES)
        };
        let (seg, pages) = match self.log_seg.take() {
            Some(s) => s,
            // a compaction found no free page for it before the end the file could have
            None if large && self.cut.is_some() => (self.alloc(FIRST_SEGMENT_PAGES), FIRST_SEGMENT_PAGES),
            None if large => (self.alloc(SEGMENT_PAGES), SEGMENT_PAGES),
            None => return Ok(()),
        };
        if self.cut.is_some() {
            self.moved += at.seg_pages as u64;
        }
        let mut link = Vec::with_capacity(8);
        link.extend_from_slice(&seg.to_le_bytes());
        link.extend_from_slice(&pages.to_le_bytes());
        let f = Store::frame(at.prev_crc, KIND_LINK, csn, &link);
        let crc = get_u32(&f, 20);
        self.store.write(at.page as u64 * PAGE as u64 + at.off as u64, &f)?;
        let mut g = self.store.inner.lock().unwrap();
        g.old_segments.push((at.page, at.seg_pages));
        let start = g.seg_start;
        g.retained.push(Stretch { page: at.page, pages: at.seg_pages, start });
        g.seg_start = Start { off: 0, prev: crc, csn: csn + 1 };
        g.wal = WalPos { page: seg, off: 0, seg_pages: pages, prev_crc: crc };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::io::SimIo;
    use super::*;

    fn sim() -> (Arc<SimIo>, Arc<dyn Io>) {
        let s = Arc::new(SimIo::new());
        let d: Arc<dyn Io> = s.clone();
        (s, d)
    }

    #[test]
    fn create_open_log_and_checkpoint_round_trip() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        assert!(store.snapshot().is_none());
        store.wal_append(1, b"first").unwrap();
        store.wal_append(2, b"second").unwrap();
        let big = vec![7u8; 3 * PAGE + 10];
        let mut cp = store.checkpoint();
        let small = cp.blob(b"hello").unwrap();
        let large = cp.blob(&big).unwrap();
        let page = cp.page(&vec![9u8; PAGE]).unwrap();
        let rel = cp.finish(b"snapshot-1", 2).unwrap();
        store.release(rel);
        store.wal_append(3, b"third").unwrap();
        assert_eq!(store.read_blob(small).unwrap(), b"hello");
        assert_eq!(store.read_blob(large).unwrap(), big);
        assert_eq!(&store.page(page).unwrap().bytes()[..3], &[9, 9, 9]);
        assert_eq!(store.read_blob(store.snapshot()).unwrap(), b"snapshot-1");

        let reopened = Store::open(io, 64).unwrap();
        assert_eq!(reopened.checkpoint_csn(), 2);
        assert_eq!(reopened.read_blob(reopened.snapshot()).unwrap(), b"snapshot-1");
        assert_eq!(reopened.read_blob(small).unwrap(), b"hello");
        assert_eq!(reopened.read_blob(large).unwrap(), big);
        let mut seen = Vec::new();
        let n = reopened.wal_replay(|csn, p| {
            seen.push((csn, p.to_vec()));
            Ok(())
        }).unwrap();
        assert_eq!(n, 1);
        assert_eq!(seen, vec![(3, b"third".to_vec())]);
        reopened.wal_append(4, b"fourth").unwrap();
        // all of it in fewer pages than a log segment took until 0.14.0
        let s = reopened.stats();
        assert!(s.used_pages < s.pages + 1 && s.pages > 4 && s.pages < SEGMENT_PAGES, "{} pages", s.pages);
    }

    #[test]
    fn log_crosses_segments_and_old_segments_are_freed() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        let payload = vec![1u8; 100_000];
        for csn in 1..=30u64 {
            store.wal_append(csn, &payload).unwrap();
        }
        let before = store.stats().used_pages;
        assert!(before > 2 * SEGMENT_PAGES, "{before}");
        let rel = store.checkpoint().finish(b"s", 30).unwrap();
        store.release(rel);
        let after = store.stats().used_pages;
        assert!(after < before - SEGMENT_PAGES, "{before} -> {after}");
        let reopened = Store::open(io, 64).unwrap();
        let n = reopened.wal_replay(|_, _| Ok(())).unwrap();
        assert_eq!(n, 0);
        reopened.wal_append(31, &payload).unwrap();
        let reopened2 = Store::open(reopened.io.clone(), 64).unwrap();
        let mut csns = Vec::new();
        reopened2.wal_replay(|c, _| {
            csns.push(c);
            Ok(())
        }).unwrap();
        assert_eq!(csns, vec![31]);
    }

    /// A compaction: what lies at the end of the file (pages, small blobs, large ones and
    /// ones read in pieces) is moved into the free pages before it, the log goes down with
    /// it, and the file is cut. Everything reads as before, also after a reopen.
    #[test]
    fn a_compaction_moves_the_end_of_the_file_down_and_cuts_it() {
        let (sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        let page_of = |i: usize| vec![(i % 251) as u8 + 1; PAGE];
        let small_of = |i: usize| vec![(i % 200) as u8 + 3; 500 + i * 37 % 3000];
        let large_of = |i: usize| vec![(i % 100) as u8 + 5; 2 * PAGE + 100 + i];
        let mut cp = store.checkpoint();
        let mut pages: Vec<u32> = (0..300).map(|i| cp.page(&page_of(i)).unwrap()).collect();
        let mut small: Vec<BlobRef> = (0..300).map(|i| cp.blob(&small_of(i)).unwrap()).collect();
        let mut large: Vec<BlobRef> = (0..30).map(|i| cp.blob(&large_of(i)).unwrap()).collect();
        let mut paged: Vec<BlobRef> = (0..30).map(|i| cp.blob_paged(&large_of(i + 50)).unwrap()).collect();
        let rel = cp.finish(b"one", 0).unwrap();
        store.release(rel);
        // two of three go: holes everywhere; then commits, so the log is at the end as well
        let mut cp = store.checkpoint();
        for i in 0..300 {
            if i % 3 != 0 {
                cp.release_pages(pages[i], 1);
                cp.release_blob(small[i]);
            }
        }
        for i in 0..30 {
            if i % 3 != 0 {
                cp.release_blob(large[i]);
                cp.release_blob(paged[i]);
            }
        }
        let rel = cp.finish(b"two", 0).unwrap();
        store.release(rel);
        for csn in 1..=40u64 {
            store.wal_append(csn, &vec![2u8; 100_000]).unwrap();
        }
        let rel = store.checkpoint().finish(b"three", 40).unwrap();
        store.release(rel);
        let before = store.stats();
        let len_before = sim.len().unwrap();

        let (mut total, mut stuck) = (0, 0);
        for pass in 0..6 {
            let mut cp = store.compaction(None, stuck, false, if pass == 0 { store.sparse_pages() } else { SparsePages::default() });
            for i in (0..300).step_by(3) {
                pages[i] = cp.settle_page(pages[i]).unwrap();
                small[i] = cp.settle_blob(small[i]).unwrap();
            }
            for i in (0..30).step_by(3) {
                large[i] = cp.settle_blob(large[i]).unwrap();
                paged[i] = cp.settle_blob(paged[i]).unwrap();
            }
            let rel = cp.finish(format!("pass {pass}").as_bytes(), 40).unwrap();
            let (moved, was_stuck) = (rel.moved(), stuck);
            stuck = rel.stuck();
            store.release(rel);
            store.truncate_tail().unwrap();
            total += moved;
            if moved == 0 && stuck == was_stuck {
                break;
            }
        }
        assert!(total > 0);
        let after = store.stats();
        // the file holds what is in use and little more: what a checkpoint needs beside
        assert!(after.pages < before.pages / 2, "{} pages before, {} after", before.pages, after.pages);
        assert!(after.pages - after.used_pages < 40, "{} of {} pages free", after.pages - after.used_pages, after.pages);
        assert!(sim.len().unwrap() <= after.pages as u64 * PAGE as u64 && sim.len().unwrap() < len_before / 2, "{} bytes before, {} after", len_before, sim.len().unwrap());
        let check = |store: &Store| {
            for i in (0..300).step_by(3) {
                assert_eq!(store.page(pages[i]).unwrap().bytes(), &page_of(i)[..], "page {i}");
                assert_eq!(store.read_blob(small[i]).unwrap(), small_of(i), "small blob {i}");
            }
            for i in (0..30).step_by(3) {
                assert_eq!(store.read_blob(large[i]).unwrap(), large_of(i), "large blob {i}");
                assert_eq!(store.read_blob(paged[i]).unwrap(), large_of(i + 50), "paged blob {i}");
                let mut piece = vec![0u8; 300];
                store.read_blob_range(paged[i], PAGE + 7, &mut piece).unwrap();
                assert_eq!(piece, &large_of(i + 50)[PAGE + 7..PAGE + 307]);
            }
        };
        check(&store);
        // the log goes on where it was moved to, and a reopen finds all of it
        store.wal_append(41, b"after").unwrap();
        let reopened = Store::open(io.clone(), 64).unwrap();
        assert_eq!(reopened.stats().pages, after.pages);
        check(&reopened);
        let mut seen = Vec::new();
        reopened.wal_replay(|csn, p| {
            seen.push((csn, p.to_vec()));
            Ok(())
        }).unwrap();
        assert_eq!(seen, vec![(41, b"after".to_vec())]);
        // and what is released now leaves nothing behind
        let mut cp = reopened.checkpoint();
        for i in (0..300).step_by(3) {
            cp.release_pages(pages[i], 1);
            cp.release_blob(small[i]);
        }
        for i in (0..30).step_by(3) {
            cp.release_blob(large[i]);
            cp.release_blob(paged[i]);
        }
        let rel = cp.finish(b"empty", 41).unwrap();
        reopened.release(rel);
        // the header, the log, the directory and the snapshot
        assert!(reopened.stats().used_pages <= 1 + SEGMENT_PAGES + 4, "{} pages in use", reopened.stats().used_pages);
    }

    /// A commit larger than a segment gets a segment of its own size. The next checkpoint
    /// takes the log to a segment of the usual size and frees the large one.
    #[test]
    fn a_segment_made_for_one_large_commit_goes_with_the_next_checkpoint() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        store.wal_append(1, b"small").unwrap();
        store.wal_append(2, &vec![9u8; 5 * 1024 * 1024]).unwrap();
        let with_large = store.stats().used_pages;
        assert!(with_large > 5 * SEGMENT_PAGES);
        let rel = store.checkpoint().finish(b"s", 2).unwrap();
        store.release(rel);
        assert!(store.stats().used_pages <= 1 + SEGMENT_PAGES + 4, "{} pages in use", store.stats().used_pages);
        store.wal_append(3, b"next").unwrap();
        let reopened = Store::open(io, 64).unwrap();
        let mut csns = Vec::new();
        reopened.wal_replay(|c, _| {
            csns.push(c);
            Ok(())
        }).unwrap();
        assert_eq!(csns, vec![3]);
        assert!(reopened.stats().used_pages <= 1 + SEGMENT_PAGES + 4);
    }

    /// A file that is opened still has its log since the checkpoint, and hands it out: the
    /// frames it replays and the ones appended from then on. What lay before the checkpoint
    /// it does not have, and says so. (It used to read the segment it was opened in from the
    /// segment's first byte with a chain value of nothing: no frame passed its checksum, so
    /// it handed out none, of that segment or of any after it, and called that all there is.)
    #[test]
    fn the_log_since_the_checkpoint_is_handed_out_after_an_open() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        let payload = |csn: u64| vec![csn as u8; 3_000 + (csn as usize % 7) * 500];
        let csns = |frames: &[(u64, Vec<u8>)]| frames.iter().map(|f| f.0).collect::<Vec<u64>>();
        // the log passes its first segments, and the checkpoint falls inside one
        for csn in 1..=30 {
            store.wal_append(csn, &payload(csn)).unwrap();
        }
        let rel = store.checkpoint().finish(b"s", 30).unwrap();
        store.release(rel);
        assert!(store.inner.lock().unwrap().sb.wal.off > 0, "the checkpoint is at the start of a segment");
        drop(store);

        // opened right after the checkpoint: nothing to hand out yet, and nothing older
        let opened = Store::open(io.clone(), 64).unwrap();
        assert_eq!(opened.wal_replay(|_, _| Ok(())).unwrap(), 0);
        assert!(opened.wal_frames_from(30).unwrap().unwrap().is_empty());
        assert!(opened.wal_frames_from(29).unwrap().is_none());
        for csn in 31..=70 {
            opened.wal_append(csn, &payload(csn)).unwrap();
        }
        assert_eq!(csns(&opened.wal_frames_from(30).unwrap().unwrap()), (31..=70).collect::<Vec<_>>());
        drop(opened);

        // opened with a log of several segments to replay, three times over
        for round in 0..3u64 {
            let top = 70 + round * 5;
            let opened = Store::open(io.clone(), 64).unwrap();
            let mut replayed = Vec::new();
            opened
                .wal_replay(|c, _| {
                    replayed.push(c);
                    Ok(())
                })
                .unwrap();
            assert_eq!(replayed, (31..=top).collect::<Vec<_>>());
            for after in [30, 31, 44, 69, top - 1, top] {
                let frames = opened.wal_frames_from(after).unwrap().expect("the log since the checkpoint");
                assert_eq!(csns(&frames), (after + 1..=top).collect::<Vec<_>>(), "after {after}");
                assert!(frames.iter().all(|(c, p)| *p == payload(*c)), "after {after}");
            }
            assert!(opened.wal_frames_from(29).unwrap().is_none());
            assert!(opened.wal_frames_from(0).unwrap().is_none());
            for csn in top + 1..=top + 5 {
                opened.wal_append(csn, &payload(csn)).unwrap();
            }
            assert_eq!(csns(&opened.wal_frames_from(top - 2).unwrap().unwrap()), (top - 1..=top + 5).collect::<Vec<_>>());
        }

        // a checkpoint of the opened file keeps what the retention allows, like any other
        let opened = Store::open(io.clone(), 64).unwrap();
        opened.set_log_retention(64 << 20);
        opened.wal_replay(|_, _| Ok(())).unwrap();
        let rel = opened.checkpoint().finish(b"s", 85).unwrap();
        opened.release(rel);
        opened.wal_append(86, &payload(86)).unwrap();
        assert_eq!(csns(&opened.wal_frames_from(30).unwrap().unwrap()), (31..=86).collect::<Vec<_>>());
        assert!(opened.wal_frames_from(29).unwrap().is_none());
    }

    /// Log kept for replicas is given back once it is no longer kept: by a later checkpoint
    /// in the session that kept it, and by the next open (which keeps none of it).
    #[test]
    fn log_kept_for_replicas_is_freed_when_it_is_kept_no_more() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        store.set_log_retention(2 * SEGMENT_PAGES as u64 * PAGE as u64);
        let payload = vec![1u8; 100_000];
        let mut csn = 0u64;
        let mut seen = Vec::new();
        for _round in 0..12 {
            for _ in 0..25 {
                csn += 1;
                store.wal_append(csn, &payload).unwrap();
            }
            let rel = store.checkpoint().finish(b"s", csn).unwrap();
            store.release(rel);
            seen.push(store.stats().used_pages);
        }
        // the segment the log is in, two kept, the header, the directory and the snapshot
        assert!(*seen.last().unwrap() <= 3 * SEGMENT_PAGES + 8, "pages in use after each checkpoint: {seen:?}");
        // the kept log is still read
        assert!(store.wal_frames_from(csn - 5).unwrap().is_some());
        drop(store);
        let reopened = Store::open(io, 64).unwrap();
        reopened.wal_replay(|_, _| Ok(())).unwrap();
        assert!(reopened.stats().used_pages <= SEGMENT_PAGES + 8, "{} pages in use after a reopen", reopened.stats().used_pages);
    }

    /// Small blobs of several sizes share pages by best fit: what one page has left over is
    /// taken by a blob that comes later. (One page at a time, in the order they come, these
    /// take half as many pages again.)
    #[test]
    fn small_blobs_go_where_they_fit_best() {
        let (_sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        let before = store.stats().used_pages;
        let mut cp = store.checkpoint();
        let sizes = [7000usize, 5000, 7000, 5000, 4000, 4000];
        let blobs: Vec<Vec<u8>> = (0..60).map(|i| vec![i as u8 + 1; sizes[i % sizes.len()]]).collect();
        let refs: Vec<BlobRef> = blobs.iter().map(|b| cp.blob(b).unwrap()).collect();
        let rel = cp.finish(b"s", 1).unwrap();
        store.release(rel);
        // 320,000 bytes are 19.6 pages; the snapshot and the directory take two more
        let pages = store.stats().used_pages - before;
        assert!(pages <= 23, "{pages} pages");
        for (b, r) in blobs.iter().zip(&refs) {
            assert_eq!(&store.read_blob(*r).unwrap(), b);
        }
        let reopened = Store::open(io, 64).unwrap();
        for (b, r) in blobs.iter().zip(&refs) {
            assert_eq!(&reopened.read_blob(*r).unwrap(), b);
        }
        // given back one by one, every page comes free: what is left is the page of the
        // new snapshot
        let mut cp = reopened.checkpoint();
        for r in &refs {
            cp.release_blob(*r);
        }
        let rel = cp.finish(b"s", 2).unwrap();
        reopened.release(rel);
        assert_eq!(reopened.stats().used_pages, before + 1);
    }

    #[test]
    fn slab_pages_are_freed_when_nothing_in_them_is_live() {
        let (_sim, io) = sim();
        let store = Store::create(io, 64).unwrap();
        let mut cp = store.checkpoint();
        let a = cp.blob(&[1u8; 100]).unwrap();
        let b = cp.blob(&[2u8; 100]).unwrap();
        assert_eq!(a.page, b.page);
        let rel = cp.finish(b"s1", 1).unwrap();
        store.release(rel);
        let used1 = store.stats().used_pages;
        let mut cp = store.checkpoint();
        cp.release_blob(a);
        let rel = cp.finish(b"s2", 2).unwrap();
        store.release(rel);
        // the half-live slab page stays; the new snapshot takes a slab page of its own
        assert_eq!(store.stats().used_pages, used1 + 1);
        let mut cp = store.checkpoint();
        cp.release_blob(b);
        let rel = cp.finish(b"s3", 3).unwrap();
        store.release(rel);
        // the emptied slab page and the page of the previous snapshot are freed
        assert_eq!(store.stats().used_pages, used1);
    }

    /// A small blob written and given back within one checkpoint (something is written again,
    /// and once more before the checkpoint ends): the page it shares stays, with what else
    /// lies there, and counts what is alive in it; a page whose blobs all went that way is
    /// free afterwards.
    #[test]
    fn a_small_blob_given_back_by_the_checkpoint_that_wrote_it_takes_no_other_with_it() {
        let (_sim, io) = sim();
        let store = Store::create(io, 64).unwrap();
        let mut cp = store.checkpoint();
        // two that fill a page, both given back; two more, one of them given back; and two
        // in a page that is still open when the checkpoint ends
        let e = cp.blob(&[5u8; SLAB_LIMIT]).unwrap();
        let f = cp.blob(&[6u8; SLAB_LIMIT]).unwrap();
        let c = cp.blob(&[3u8; SLAB_LIMIT]).unwrap();
        let d = cp.blob(&[4u8; SLAB_LIMIT]).unwrap();
        let a = cp.blob(&[1u8; 100]).unwrap();
        let b = cp.blob(&[2u8; 200]).unwrap();
        assert!(e.page == f.page && c.page == d.page && a.page == b.page && e.page != c.page && c.page != a.page && a.page != e.page);
        for r in [e, f, d, a] {
            cp.release_blob(r);
        }
        let rel = cp.finish(b"s1", 1).unwrap();
        store.release(rel);
        let live = |page: u32| store.inner.lock().unwrap().live[page as usize];
        // the snapshot of two bytes lies in the page that was open
        assert_eq!((live(b.page), live(c.page)), (202, SLAB_LIMIT as u32));
        assert!(store.inner.lock().unwrap().used(b.page) && store.inner.lock().unwrap().used(c.page) && !store.inner.lock().unwrap().used(e.page));
        // whatever is written from here on leaves them alone
        for round in 2..6u64 {
            let mut cp = store.checkpoint();
            for i in 0..30u8 {
                cp.page(&[i; PAGE]).unwrap();
                cp.blob(&[i; 3000]).unwrap();
            }
            let rel = cp.finish(b"more", round).unwrap();
            store.release(rel);
            assert_eq!(store.read_blob(b).unwrap(), vec![2u8; 200]);
            assert_eq!(store.read_blob(c).unwrap(), vec![3u8; SLAB_LIMIT]);
        }
        // and they go like any other
        let mut cp = store.checkpoint();
        cp.release_blob(c);
        let rel = cp.finish(b"last", 6).unwrap();
        store.release(rel);
        assert!(!store.inner.lock().unwrap().used(c.page));
    }

    /// A new file's log is in a segment of one page, and every segment it goes on in is
    /// twice as long as the one before, up to `SEGMENT_PAGES`; a commit too long for that
    /// gets a segment of its size. Every commit is replayed across them, in order. (Until
    /// 0.14.0 the first segment was a megabyte, and so was a new file.)
    #[test]
    fn the_log_starts_in_one_page_and_its_segments_double() {
        let (sim, io) = sim();
        let store = Store::create(io.clone(), 64).unwrap();
        assert!(store.stats().pages <= 4 && sim.len().unwrap() <= 4 * PAGE as u64, "{} pages, {} bytes", store.stats().pages, sim.len().unwrap());
        let segment = |store: &Store| store.inner.lock().unwrap().wal.seg_pages;
        let payload = |csn: u64| vec![csn as u8; 3000 + (csn % 7) as usize * 100];
        let mut sizes = vec![segment(&store)];
        for csn in 1..=1200u64 {
            store.wal_append(csn, &payload(csn)).unwrap();
            if segment(&store) != *sizes.last().unwrap() {
                sizes.push(segment(&store));
            }
        }
        assert_eq!(sizes, [1, 2, 4, 8, 16, 32, 64, 64][..sizes.len()], "{sizes:?}");
        assert!(sizes.len() >= 7, "{sizes:?}");
        // one commit of five pages while the log is in a short segment
        let (_sim2, io2) = self::sim();
        let short = Store::create(io2.clone(), 64).unwrap();
        short.wal_append(1, &vec![1u8; 5 * PAGE]).unwrap();
        assert_eq!(segment(&short), 6);
        short.wal_append(2, &vec![2u8; 100]).unwrap();
        short.wal_append(3, &vec![3u8; PAGE]).unwrap();
        assert_eq!(segment(&short), 12);
        let reopened = Store::open(io2, 64).unwrap();
        let mut seen = Vec::new();
        reopened.wal_replay(|csn, p| {
            seen.push((csn, p.len()));
            Ok(())
        }).unwrap();
        assert_eq!(seen, [(1, 5 * PAGE), (2, 100), (3, PAGE)]);
        // and the 1200 of the first file, after the process ended without a checkpoint
        let reopened = Store::open(io, 64).unwrap();
        let mut next = 1u64;
        let n = reopened.wal_replay(|csn, p| {
            assert_eq!((csn, p), (next, &payload(next)[..]));
            next += 1;
            Ok(())
        }).unwrap();
        assert_eq!(n, 1200);
        // the segments the log has left go with the next checkpoint, all of them
        let before = reopened.stats().used_pages;
        let rel = reopened.checkpoint().finish(b"s", 1200).unwrap();
        reopened.release(rel);
        assert!(reopened.stats().used_pages <= SEGMENT_PAGES + 4 && before > 3 * SEGMENT_PAGES, "{before} pages in use, then {}", reopened.stats().used_pages);
    }

    /// A compaction leaves the log in a segment of one page, wherever the segment it was in
    /// lay: at the beginning of the file (where the log of every file of before 0.14.0
    /// began), before the end the file could have, across it, or beyond it. The megabyte it
    /// leaves comes free, and the file ends where what it holds ends. (The first builds
    /// with `VACUUM` looked for another megabyte in a row before that end, and only when
    /// the segment began at or beyond it: a segment across that end stayed, with most of a
    /// megabyte of free pages before it, and so did one at the beginning of a small file.)
    #[test]
    fn a_compaction_leaves_the_log_in_one_page_wherever_it_lay() {
        let page_of = |i: u32| vec![(i % 251) as u8; PAGE];
        // `kept` of 400 pages stay; the log is taken through `commits` of 100 KB first
        for (kept, commits) in [(400u32, 0u64), (400, 25), (200, 25), (100, 25), (40, 25), (10, 25), (397, 60), (150, 60), (3, 60)] {
            let (sim, io) = sim();
            let store = Store::create(io.clone(), 64).unwrap();
            // as a file of before 0.14.0 began: a megabyte of log before anything else
            {
                let mut g = store.inner.lock().unwrap();
                let seg = g.alloc(SEGMENT_PAGES);
                let first = (g.wal.page, g.wal.seg_pages);
                g.old_segments.push(first);
                g.wal = WalPos { page: seg, off: 0, seg_pages: SEGMENT_PAGES, prev_crc: 0 };
            }
            let mut cp = store.checkpoint();
            let mut pages: Vec<u32> = (0..400).map(|i| cp.page(&page_of(i)).unwrap()).collect();
            let rel = cp.finish(b"one", 0).unwrap();
            store.release(rel);
            for csn in 1..=commits {
                store.wal_append(csn, &vec![2u8; 100_000]).unwrap();
            }
            let mut cp = store.checkpoint();
            let step = (400 / kept) as usize;
            let live: Vec<usize> = (0..400).filter(|i| i % step == 0).take(kept as usize).collect();
            for i in 0..400 {
                if !live.contains(&i) {
                    cp.release_pages(pages[i], 1);
                }
            }
            let rel = cp.finish(b"two", commits).unwrap();
            store.release(rel);
            let ctx = format!("{kept} pages kept, {commits} commits");
            let (log, end) = {
                let g = store.inner.lock().unwrap();
                (g.wal, g.possible_end(0))
            };
            assert_eq!(log.seg_pages, SEGMENT_PAGES, "{ctx}");
            let before = store.stats().pages;
            let (mut stuck, mut passes) = (0, 0);
            while store.compaction_due(stuck) {
                let mut cp = store.compaction(None, stuck, false, SparsePages::default());
                for &i in &live {
                    pages[i] = cp.settle_page(pages[i]).unwrap();
                }
                let rel = cp.finish(format!("pass {passes}").as_bytes(), commits).unwrap();
                stuck = rel.stuck();
                store.release(rel);
                store.truncate_tail().unwrap();
                passes += 1;
                assert!(passes <= 4, "{ctx}: a fifth compaction (the log began at page {} and the file could end at {end})", log.page);
            }
            let after = store.stats();
            let at = store.inner.lock().unwrap().wal;
            assert_eq!(at.seg_pages, FIRST_SEGMENT_PAGES, "{ctx}");
            // what is in use, and what a checkpoint writes beside it
            let free = after.pages - after.used_pages;
            assert!(after.used_pages <= kept + 6 && free <= after.used_pages / 64 + 12, "{ctx}: {} of {} pages free, {} in use (the log began at page {}, the file had {before} pages and could end at {end})", free, after.pages, after.used_pages, log.page);
            assert!(sim.len().unwrap() <= after.pages as u64 * PAGE as u64, "{ctx}");
            for &i in &live {
                assert_eq!(store.page(pages[i]).unwrap().bytes(), &page_of(i as u32)[..], "{ctx}: page {i}");
            }
            // the log goes on from there, and a file opened again has all of it
            store.wal_append(commits + 1, b"after").unwrap();
            let reopened = Store::open(io, 64).unwrap();
            assert_eq!(reopened.stats().pages, after.pages, "{ctx}");
            let mut seen = Vec::new();
            reopened.wal_replay(|csn, p| {
                seen.push((csn, p.to_vec()));
                Ok(())
            }).unwrap();
            assert_eq!(seen, vec![(commits + 1, b"after".to_vec())], "{ctx}");
            for &i in &live {
                assert_eq!(reopened.page(pages[i]).unwrap().bytes(), &page_of(i as u32)[..], "{ctx}: page {i} after a reopen");
            }
        }
    }

    /// While compacting, a small blob the checkpoint wrote itself lies where it belongs:
    /// asked to settle it (its owner had it to write and then went through everything it
    /// holds), the checkpoint leaves it. Its page is not in the file yet.
    #[test]
    fn a_compaction_leaves_the_small_blobs_it_wrote_itself() {
        let (_sim, io) = sim();
        let store = Store::create(io, 64).unwrap();
        let mut cp = store.checkpoint();
        for i in 0..20u8 {
            cp.page(&[i; PAGE]).unwrap();
        }
        let rel = cp.finish(b"one", 1).unwrap();
        store.release(rel);
        let pages = store.stats().pages;
        let mut cp = store.compaction(None, 0, false, SparsePages::default());
        // every free page of the file taken: what is written now lies beyond its end, which
        // is where a compaction looks for what it has to move
        let mut last = 0;
        while last < pages {
            last = cp.page(&[7u8; PAGE]).unwrap();
        }
        let r = cp.blob(&[9u8; 500]).unwrap();
        assert!(r.page >= pages, "page {} of {pages}", r.page);
        assert!(!cp.unsettled(r));
        let settled = cp.settle_blob(r).unwrap();
        assert_eq!((settled.page, settled.off, settled.len), (r.page, r.off, r.len));
        let rel = cp.finish(b"two", 2).unwrap();
        store.release(rel);
        assert_eq!(store.read_blob(r).unwrap(), vec![9u8; 500]);
    }

    #[test]
    fn crashes_during_commits_and_checkpoints_keep_a_consistent_prefix() {
        let mut seed = 1u64;
        let mut outcomes = (0usize, 0usize);
        for round in 0..200u64 {
            let (sim, io) = sim();
            let store = Store::create(io.clone(), 64).unwrap();
            let mut acked = 0u64;
            let mut cp_csn = 0u64;
            // crash somewhere in the next few I/O calls
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(round);
            let fail = 1 + (seed >> 33) % 40;
            sim.fail_after(fail);
            let mut csn = 0u64;
            #[allow(unused_assignments)]
            let mut last_err: Option<Error> = None;
            #[allow(unused_assignments, clippy::needless_late_init)]
            loop {
                csn += 1;
                let payload = vec![(csn % 251) as u8; (csn as usize * 977) % 5000 + 1];
                if csn % 7 == 0 {
                    let mut cp = store.checkpoint();
                    let r = cp.blob(&payload).and_then(|_| cp.finish(&csn.to_le_bytes(), csn - 1));
                    match r {
                        Ok(rel) => {
                            store.release(rel);
                            cp_csn = csn - 1;
                        }
                        Err(e) => {
                            last_err = Some(e);
                            break;
                        }
                    }
                    csn -= 1;
                    continue;
                }
                match store.wal_append(csn, &payload) {
                    Ok(()) => acked = csn,
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            assert!(last_err.is_some());
            sim.crash(round);
            let reopened = Store::open(io, 64).expect("a superblock survives");
            assert!(reopened.checkpoint_csn() == cp_csn || reopened.checkpoint_csn() + 7 >= cp_csn, "checkpoint {} vs {}", reopened.checkpoint_csn(), cp_csn);
            let mut next = reopened.checkpoint_csn() + 1;
            let mut replayed = reopened.checkpoint_csn();
            reopened
                .wal_replay(|c, p| {
                    assert_eq!(c, next, "commits replay in order without gaps");
                    assert_eq!(p[0], (c % 251) as u8);
                    assert_eq!(p.len(), (c as usize * 977) % 5000 + 1);
                    next += 1;
                    replayed = c;
                    Ok(())
                })
                .unwrap();
            assert!(replayed >= acked, "acked commit {acked} lost (replayed to {replayed})");
            assert!(replayed <= acked + 1, "more than the one unacked commit appeared: {replayed} vs {acked}");
            if replayed > acked {
                outcomes.1 += 1;
            } else {
                outcomes.0 += 1;
            }
            // the store keeps working after recovery
            reopened.wal_append(replayed + 1, b"after").unwrap();
            let rel = reopened.checkpoint().finish(b"after", replayed + 1).unwrap();
            reopened.release(rel);
        }
        assert!(outcomes.0 > 0 && outcomes.1 > 0, "{outcomes:?}");
    }

    /// The bytes of blob `seed` of a checkpoint in the simulation below.
    fn sim_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len).map(|_| (splitmix_test(&mut x) & 0xFF) as u8).collect()
    }

    fn splitmix_test(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn sim_snapshot(blobs: &[(BlobRef, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (r, seed) in blobs {
            for v in [r.page, r.off, r.len, r.crc] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&seed.to_le_bytes());
        }
        out
    }

    fn sim_blobs(snapshot: &[u8]) -> Vec<(BlobRef, u64)> {
        snapshot.chunks_exact(24).map(|c| (BlobRef { page: get_u32(c, 0), off: get_u32(c, 4), len: get_u32(c, 8), crc: get_u32(c, 12) }, get_u64(c, 16))).collect()
    }

    /// One process writes (commits, checkpoints, compactions that cut the file), another
    /// follows its log and reads the blobs of the checkpoint it has pinned, which the writer
    /// keeps out of its allocations. The follower never reads a wrong byte or a checksum
    /// that fails, reads every commit as it was written, and finds out by itself when the
    /// log it was reading has been written over (then it starts from the newest checkpoint).
    #[test]
    fn a_follower_reads_what_it_pinned_and_every_commit() {
        let mut totals = (0, 0);
        for seed in 0..24u64 {
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1;
            let (_sim, io) = sim();
            let writer = Store::create(io.clone(), 64).unwrap();
            let follower = Store::open(io.clone(), 16).unwrap();
            let mut payloads: HashMap<u64, Vec<u8>> = HashMap::new();
            // the blobs of the writer's newest checkpoint
            let mut live: Vec<(BlobRef, u64)> = Vec::new();
            let mut next_seed = 1u64;
            let (mut breaks, mut rebases, mut compactions, mut followed) = (0, 0, 0, 0u64);
            for _ in 0..300 {
                match splitmix_test(&mut rng) % 10 {
                    0..=4 => {
                        // a commit; now and then one that takes more than a segment
                        let csn = writer.tip() + 1;
                        let len = if splitmix_test(&mut rng) % 8 == 0 { 70_000 + (splitmix_test(&mut rng) % 200_000) as usize } else { 1 + (splitmix_test(&mut rng) % 3000) as usize };
                        let p = sim_bytes(csn ^ seed << 32, len);
                        writer.wal_append(csn, &p).unwrap();
                        payloads.insert(csn, p);
                    }
                    5..=6 => {
                        // a checkpoint (or a compaction): some blobs written again, some given
                        // back, some new
                        let compact = splitmix_test(&mut rng) % 3 == 0;
                        let mut cp = if compact { writer.compaction(None, 0, false, SparsePages::default()) } else { writer.checkpoint() };
                        let mut next: Vec<(BlobRef, u64)> = Vec::new();
                        for (r, s) in std::mem::take(&mut live) {
                            match splitmix_test(&mut rng) % 4 {
                                0 => cp.release_blob(r),
                                1 => {
                                    cp.release_blob(r);
                                    let r = cp.blob(&sim_bytes(s, r.len as usize)).unwrap();
                                    next.push((r, s));
                                }
                                _ => next.push((cp.settle_blob(r).unwrap(), s)),
                            }
                        }
                        for _ in 0..splitmix_test(&mut rng) % 6 {
                            let len = 1 + (splitmix_test(&mut rng) % (3 * PAGE as u64)) as usize;
                            let s = next_seed;
                            next_seed += 1;
                            next.push((cp.blob(&sim_bytes(s, len)).unwrap(), s));
                        }
                        let rel = cp.finish(&sim_snapshot(&next), writer.tip()).unwrap();
                        live = next;
                        // the follower's checkpoint is excluded while it reads it
                        let pinned = follower.superblock();
                        if pinned.seq != writer.epoch() {
                            writer.set_excluded(writer.directory_used(pinned.directory).unwrap(), None);
                        } else {
                            writer.set_excluded(Vec::new(), None);
                        }
                        writer.release(rel);
                        if compact {
                            writer.truncate_tail().unwrap();
                            compactions += 1;
                        }
                    }
                    _ => {
                        // the follower reads the commits published so far and its blobs
                        let upto = writer.tip();
                        let mut got = Vec::new();
                        if follower.follow(Some(upto), |csn, p| {
                            got.push(csn);
                            assert_eq!(p, &payloads[&csn][..], "seed {seed}: commit {csn} read wrong");
                            Ok(())
                        }).unwrap() == Followed::Broken {
                            breaks += 1;
                            // from the newest checkpoint, as a process re-bases
                            let sb = writer.superblock();
                            follower.load_epoch(sb).unwrap();
                            follower.sweep_pool();
                            rebases += 1;
                            assert_eq!(follower.follow(Some(upto), |csn, p| {
                                assert_eq!(p, &payloads[&csn][..], "seed {seed}: commit {csn} read wrong after a re-base");
                                Ok(())
                            }).unwrap(), Followed::Reached, "seed {seed}");
                        } else if splitmix_test(&mut rng) % 3 == 0 && follower.epoch() != writer.epoch() {
                            // a re-base of its own accord
                            follower.load_epoch(writer.superblock()).unwrap();
                            follower.sweep_pool();
                            follower.follow(Some(upto), |_, _| Ok(())).unwrap();
                            rebases += 1;
                        }
                        followed += got.len() as u64;
                        assert_eq!(follower.tip(), upto, "seed {seed}");
                        let sb = follower.superblock();
                        if !sb.snapshot.is_none() {
                            for (r, s) in sim_blobs(&follower.read_blob(sb.snapshot).unwrap()) {
                                assert_eq!(follower.read_blob(r).unwrap(), sim_bytes(s, r.len as usize), "seed {seed}: a blob of checkpoint {}", sb.seq);
                            }
                        }
                    }
                }
            }
            assert!(followed > 0 && rebases > 0, "seed {seed}: followed {followed}, re-based {rebases}, broke {breaks}, compacted {compactions}");
            totals.0 += breaks;
            totals.1 += compactions;
        }
        // the log was written over under the follower, and files were cut short
        assert!(totals.0 > 10 && totals.1 > 50, "{totals:?}");
    }

    /// A process wrote the link to a new segment and died before the commit that was to go
    /// there. One process reads to the end of the chain (it opens the file alone), another
    /// only what is published; whichever writes next writes over the link, and the other
    /// reads that commit. (The first used to follow the link and wait in the new segment
    /// for a commit the second wrote in the link's place: `the log ends before commit N,
    /// which another process published`. And the segment, which no checkpoint knew, was
    /// marked used by the one and free for the other.)
    #[test]
    fn a_link_no_commit_follows_is_not_part_of_the_log() {
        for links in 1..=2u32 {
            let (_sim, io) = sim();
            let writer = Store::create(io.clone(), 64).unwrap();
            writer.wal_append(1, b"first").unwrap();
            writer.wal_append(2, b"second").unwrap();
            // the link, and with `links` 2 the link a first commit of a new segment leaves
            // when it does not fit there either
            let at = writer.inner.lock().unwrap().wal;
            let pages = writer.inner.lock().unwrap().pages;
            let (seg, far) = (pages + 3, pages + 9);
            let mut payload = Vec::new();
            payload.extend_from_slice(&seg.to_le_bytes());
            payload.extend_from_slice(&1u32.to_le_bytes());
            let f = Store::frame(at.prev_crc, KIND_LINK, 3, &payload);
            let crc = get_u32(&f, 20);
            io.write_at(at.page as u64 * PAGE as u64 + at.off as u64, &f).unwrap();
            if links == 2 {
                let mut payload = Vec::new();
                payload.extend_from_slice(&far.to_le_bytes());
                payload.extend_from_slice(&2u32.to_le_bytes());
                io.write_at(seg as u64 * PAGE as u64, &Store::frame(crc, KIND_LINK, 3, &payload)).unwrap();
            }
            io.sync().unwrap();
            // read to the end of the chain, as at open
            let reader = Store::open(io.clone(), 64).unwrap();
            let mut got = Vec::new();
            assert_eq!(reader.wal_replay(|csn, p| {
                got.push((csn, p.to_vec()));
                Ok(())
            }).unwrap(), 2);
            {
                let g = reader.inner.lock().unwrap();
                assert_eq!((g.wal, g.tip), (at, 2), "{links} link(s): the reader stays before them");
                assert!(g.pages <= seg || !g.used(seg), "{links} link(s): the segment a link named is free");
                assert!(g.old_segments.is_empty() && g.retained.is_empty(), "{links} link(s): no segment was left behind");
            }
            assert!(!reader.more_after_tip().unwrap());
            // the next commit goes where the link was, and is read from there
            writer.wal_append(3, b"third").unwrap();
            assert_eq!(writer.inner.lock().unwrap().wal.page, at.page);
            assert_eq!(reader.follow(Some(3), |csn, p| {
                got.push((csn, p.to_vec()));
                Ok(())
            }).unwrap(), Followed::Reached, "{links} link(s)");
            assert_eq!(got, vec![(1, b"first".to_vec()), (2, b"second".to_vec()), (3, b"third".to_vec())]);
            // and a link a commit does follow is followed, its segment in use
            let large = vec![5u8; 3 * PAGE];
            reader.wal_append(4, &large).unwrap();
            let next = reader.inner.lock().unwrap().wal;
            assert_ne!(next.page, at.page);
            assert_eq!(writer.follow(Some(4), |csn, p| {
                assert_eq!((csn, p), (4, &large[..]));
                Ok(())
            }).unwrap(), Followed::Reached, "{links} link(s)");
            let g = writer.inner.lock().unwrap();
            assert_eq!((g.wal, g.tip), (next, 4));
            assert!((next.page..next.page + next.seg_pages).all(|q| g.used(q)));
            assert_eq!(g.old_segments, vec![(at.page, at.seg_pages)]);
        }
    }
}

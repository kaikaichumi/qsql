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
const LINK_LEN: usize = FRAME_HDR + 8;
const KIND_COMMIT: u8 = 1;
const KIND_LINK: u8 = 2;
/// Pages per log segment (1 MiB).
pub const SEGMENT_PAGES: u32 = 64;
/// Blobs up to this size share pages; larger ones get pages of their own.
const SLAB_LIMIT: usize = PAGE / 2;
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
    /// Completed segments still readable, oldest first: (first page, pages, the chain value
    /// before their first frame, the csn of their first frame).
    retained: Vec<(u32, u32, u32, u64)>,
    retain_bytes: u64,
    /// The chain value at the start of the current segment and its first csn.
    seg_start: (u32, u64),
}

impl Inner {
    fn used(&self, p: u32) -> bool {
        self.used[(p / 64) as usize] >> (p % 64) & 1 == 1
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
            if p % 64 == 0 && self.used[(p / 64) as usize] == u64::MAX {
                // a full word: skip it
                run = 0;
                p += 64;
                start = p;
                continue;
            }
            if self.used(p) {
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

    fn directory_bytes(&self, frees: &[(u32, u32)]) -> Vec<u8> {
        let mut used = self.used.clone();
        let mut freed = vec![0u64; used.len()];
        for &(page, n) in frees {
            for q in page..page + n {
                used[(q / 64) as usize] &= !(1 << (q % 64));
                freed[(q / 64) as usize] |= 1 << (q % 64);
            }
        }
        let pages = self.pages as usize;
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
        out
    }

    fn load_directory(&mut self, b: &[u8]) -> Result<()> {
        let corrupt = || Error::Corrupt("page directory".into(), "truncated".into());
        if b.len() < 4 {
            return Err(corrupt());
        }
        let pages = get_u32(b, 0) as usize;
        let words = pages.div_ceil(64);
        if b.len() != 4 + words * 8 + pages * 8 {
            return Err(corrupt());
        }
        self.pages = pages as u32;
        self.used = (0..words).map(|i| get_u64(b, 4 + i * 8)).collect();
        let at = 4 + words * 8;
        self.crc = (0..pages).map(|i| get_u32(b, at + i * 4)).collect();
        let at = at + pages * 4;
        self.live = (0..pages).map(|i| get_u32(b, at + i * 4)).collect();
        self.cursor = 1;
        Ok(())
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
            inner: Mutex::new(Inner { used: Vec::new(), pages: 0, cursor: 1, crc: Vec::new(), live: Vec::new(), sb: Superblock::default(), wal: WalPos::default(), wal_since: 0, old_segments: Vec::new(), retained: Vec::new(), retain_bytes: 0, seg_start: (0, 0) }),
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
            let seg = g.alloc(SEGMENT_PAGES);
            g.wal = WalPos { page: seg, off: 0, seg_pages: SEGMENT_PAGES, prev_crc: 0 };
        }
        let sb = store.write_checkpoint(BlobRef::NONE, 0, &[])?;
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
            inner: Mutex::new(Inner { used: Vec::new(), pages: 0, cursor: 1, crc: Vec::new(), live: Vec::new(), sb, wal: sb.wal, wal_since: 0, old_segments: Vec::new(), retained: Vec::new(), retain_bytes: 0, seg_start: (0, 0) }),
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

    /// Every intact commit frame with a csn above `after`, from the retained segments and the
    /// current one, oldest first; None if the log that far back is no longer retained.
    pub fn wal_frames_from(&self, after: u64) -> Result<Option<Vec<(u64, Vec<u8>)>>> {
        let (segments, current, tail) = {
            let g = self.inner.lock().unwrap();
            (g.retained.clone(), (g.wal.page, g.wal.seg_pages, g.seg_start.0, g.seg_start.1), g.wal)
        };
        let mut chain: Vec<(u32, u32, u32, u64)> = segments;
        chain.push(current);
        // the oldest retained segment must start at or before the first wanted frame
        let first_wanted = after + 1;
        let start = chain.iter().rposition(|s| s.3 <= first_wanted);
        let Some(start) = start else { return Ok(None) };
        if chain[start].3 > first_wanted && start == 0 {
            return Ok(None);
        }
        let mut out = Vec::new();
        let mut hdr = [0u8; FRAME_HDR];
        for (i, &(page, pages, prev, _)) in chain.iter().enumerate().skip(start) {
            let mut pos = WalPos { page, off: 0, seg_pages: pages, prev_crc: prev };
            let end = if i + 1 == chain.len() { tail.off as usize } else { pages as usize * PAGE };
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
        put_u32(&mut f, 0, WAL_MAGIC);
        f[4] = kind;
        put_u32(&mut f, 8, payload.len() as u32);
        put_u64(&mut f, 12, csn);
        let crc = Self::frame_crc(prev_crc, kind, csn, payload);
        put_u32(&mut f, 20, crc);
        f[FRAME_HDR..].copy_from_slice(payload);
        f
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
        self.check_poison()?;
        let need = FRAME_HDR + payload.len();
        let (writes, since) = {
            let mut g = self.inner.lock().unwrap();
            let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
            let remaining = g.wal.seg_pages as usize * PAGE - g.wal.off as usize;
            if remaining < need + LINK_LEN {
                let n = SEGMENT_PAGES.max((need + LINK_LEN).div_ceil(PAGE) as u32);
                let seg = g.alloc(n);
                let mut link = Vec::with_capacity(8);
                link.extend_from_slice(&seg.to_le_bytes());
                link.extend_from_slice(&n.to_le_bytes());
                let f = Self::frame(g.wal.prev_crc, KIND_LINK, csn, &link);
                let crc = get_u32(&f, 20);
                writes.push((g.wal.page as u64 * PAGE as u64 + g.wal.off as u64, f));
                let done = (g.wal.page, g.wal.seg_pages);
                g.old_segments.push(done);
                let (start_prev, start_csn) = g.seg_start;
                g.retained.push((done.0, done.1, start_prev, start_csn));
                g.seg_start = (crc, csn);
                g.wal = WalPos { page: seg, off: 0, seg_pages: n, prev_crc: crc };
            }
            if g.wal.off == 0 {
                g.seg_start = (g.wal.prev_crc, csn);
            }
            let f = Self::frame(g.wal.prev_crc, KIND_COMMIT, csn, payload);
            let crc = get_u32(&f, 20);
            writes.push((g.wal.page as u64 * PAGE as u64 + g.wal.off as u64, f));
            g.wal.off += need as u32;
            g.wal.prev_crc = crc;
            g.wal_since += need as u64;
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
    /// marked used. Returns the number of commits replayed.
    pub fn wal_replay(&self, mut f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<usize> {
        let mut pos = self.inner.lock().unwrap().sb.wal;
        let mut n = 0usize;
        let mut hdr = [0u8; FRAME_HDR];
        loop {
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
                let mut g = self.inner.lock().unwrap();
                g.grow_to(seg + pages);
                for q in seg..seg + pages {
                    g.set_used(q, true);
                }
                g.old_segments.push((pos.page, pos.seg_pages));
                pos = WalPos { page: seg, off: 0, seg_pages: pages, prev_crc: crc };
                continue;
            }
            f(csn, &payload)?;
            n += 1;
            pos.off += (FRAME_HDR + len) as u32;
            pos.prev_crc = crc;
        }
        let mut g = self.inner.lock().unwrap();
        g.wal = pos;
        g.wal_since = 0;
        Ok(n)
    }

    /// Start a checkpoint: pages and blobs written through it become visible to future opens
    /// once `finish` succeeds.
    pub fn checkpoint(&self) -> Checkpoint<'_> {
        Checkpoint { store: self, slab: Vec::new(), slab_page: None, allocated: Vec::new(), crc_updates: Vec::new(), live_updates: Vec::new(), frees: Vec::new() }
    }

    /// Write the directory and the superblock for a new checkpoint. `frees` are pages the
    /// checkpoint releases; they are shown free in the directory but stay used in memory
    /// until `release`.
    fn write_checkpoint(&self, snapshot: BlobRef, csn: u64, frees: &[(u32, u32)]) -> Result<Superblock> {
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
            let bytes = g.directory_bytes(frees);
            let dir_ref = BlobRef { page: dir_page, off: 0, len: bytes.len() as u32, crc: crc32fast::hash(&bytes) };
            let seq = g.sb.seq + 1;
            let sb = Superblock { seq, csn, snapshot, directory: dir_ref, wal: g.wal, pages: g.pages };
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

/// Pages freed by a checkpoint, to hand back with `Store::release`.
#[must_use]
pub struct Released {
    frees: Vec<(u32, u32)>,
}

pub struct Checkpoint<'a> {
    store: &'a Store,
    slab: Vec<u8>,
    slab_page: Option<u32>,
    allocated: Vec<(u32, u32)>,
    crc_updates: Vec<(u32, u32)>,
    live_updates: Vec<(u32, u32)>,
    frees: Vec<(u32, u32)>,
}

impl Checkpoint<'_> {
    fn alloc(&mut self, n: u32) -> u32 {
        let p = self.store.inner.lock().unwrap().alloc(n);
        self.allocated.push((p, n));
        p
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
        if self.slab.len() + data.len() > PAGE {
            self.flush_slab()?;
        }
        if self.slab_page.is_none() {
            self.slab_page = Some(self.alloc(1));
            self.slab.clear();
        }
        let off = self.slab.len() as u32;
        self.slab.extend_from_slice(data);
        Ok(BlobRef { page: self.slab_page.unwrap(), off, len: data.len() as u32, crc })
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

    fn flush_slab(&mut self) -> Result<()> {
        if let Some(p) = self.slab_page.take() {
            let live = self.slab.len() as u32;
            self.slab.resize(PAGE, 0);
            self.store.write(p as u64 * PAGE as u64, &self.slab)?;
            self.crc_updates.push((p, crc32fast::hash(&self.slab)));
            self.live_updates.push((p, live));
            self.slab.clear();
        }
        Ok(())
    }

    /// Give back the pages of a blob written by an earlier checkpoint; a shared page is freed
    /// once nothing in it is live.
    pub fn release_blob(&mut self, r: BlobRef) {
        if r.is_none() {
            return;
        }
        let n = r.pages();
        if n > 0 {
            self.frees.push((r.page, n));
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
        self.flush_slab()?;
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
        // log segments the tail has moved past are replayed no more; the newest ones within
        // the retention stay readable for replicas (in this session only: the directory
        // shows them free, so a reopen starts without them)
        {
            let mut g = self.store.inner.lock().unwrap();
            let old_segments = std::mem::take(&mut g.old_segments);
            self.frees.extend(old_segments);
            let mut kept = 0u64;
            let mut keep = 0usize;
            for s in g.retained.iter().rev() {
                let bytes = s.1 as u64 * PAGE as u64;
                if kept + bytes > g.retain_bytes {
                    break;
                }
                kept += bytes;
                keep += 1;
            }
            let drop_n = g.retained.len() - keep;
            g.retained.drain(..drop_n);
            let still: std::collections::HashSet<u32> = g.retained.iter().map(|s| s.0).collect();
            self.frees.retain(|f| !still.contains(&f.0));
        }
        let frees = std::mem::take(&mut self.frees);
        let sb = self.store.write_checkpoint(snap, csn, &frees)?;
        let mut g = self.store.inner.lock().unwrap();
        g.sb = sb;
        g.wal_since = 0;
        Ok(Released { frees })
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
        let s = reopened.stats();
        assert!(s.used_pages < s.pages + 1 && s.pages > SEGMENT_PAGES);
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
}

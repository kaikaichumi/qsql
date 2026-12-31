//! Several processes on one database file. Every process keeps its own state and follows the
//! file's log; what is here is how they agree on who writes, which commit and which
//! checkpoint are the newest, and which pages nobody may write over yet.
//!
//! Two means, neither of which changes the file:
//! - Locks on single bytes of the database file far beyond its end (`BASE`), where no read
//!   or write ever reaches: who is there, who writes, and whether a process that held
//!   something still lives (the operating system lets go of a dead process's locks, however
//!   it ended).
//! - A small block of memory the processes share by a name made from the file's identity
//!   (`Block`): the newest durable commit and checkpoint, and per process the checkpoints
//!   whose pages it may still read. A statement looks at it with one load instead of a
//!   system call.
//!
//! `OsCoord` is the real thing (Windows, Linux, macOS); `SimCoord` is the same for the
//! simulations, with processes that can be killed at any point.

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::BlobRef;

/// Where the lock bytes begin: beyond any file there will be, and below what every file
/// system takes for an offset (on Windows a lock is mandatory for reads and writes, so the
/// bytes must never be where data is).
pub const BASE: u64 = 1 << 62;
/// Held while a process opens or closes, so that "am I alone" has one answer at a time.
pub const INIT: u64 = 0;
/// Held shared by every process that has the file open; taken exclusively, "I am alone".
pub const PRESENT: u64 = 1;
/// The write transaction: one process's at a time (and within it, one thread's).
pub const TXN: u64 = 2;
/// Appending to the log, publishing, checkpointing: one process at a time.
pub const COMMIT: u64 = 3;
/// Held by a replica: the others may read the file and not write it.
pub const REPLICA: u64 = 4;
/// Held shared by every process that has the file open read-only (`FileIo::open_read_only`)
/// on Unix, where nothing else keeps those and the processes that share the file for
/// writing apart (on Windows their share modes do).
pub const READER: u64 = 5;
/// A byte nobody locks. On macOS a `flock` covers every byte, so asking whether this one
/// could be write-locked tells a whole-file lock from the byte locks of the processes that
/// share the file (those two kinds stand against each other there, and not on Linux).
#[cfg(target_os = "macos")]
pub const LOOK: u64 = 6;
/// Bytes whose shared locks say the block's token: a process that finds another block
/// under the same name than the one the others share (another container, another Windows
/// session) sees the token differ.
const TOKEN: u64 = 64;
const TOKEN_BITS: u32 = 16;
/// One per process slot: held by the slot's owner, free when it is dead.
const SLOT: u64 = 256;
/// The processes that can have a file open at once.
pub const SLOTS: usize = 256;
/// One per ticket of the lines for TXN and COMMIT (by number, modulo): held by the process
/// that has the ticket, while it waits and while it holds the lock (see `Queue`).
const QUEUE: [u64; 2] = [1024, 2048];
const QUEUE_BYTES: u64 = 1024;
/// One per retrieval index (by id, modulo): held while a process embeds its waiting chunks.
const EMBED: u64 = 4096;
const EMBED_LOCKS: u32 = 256;

pub fn slot_byte(i: usize) -> u64 {
    SLOT + i as u64
}

/// The lock byte of ticket `t` in line `which` (0: TXN, 1: COMMIT).
pub fn queue_byte(which: usize, t: u64) -> u64 {
    QUEUE[which] + t % QUEUE_BYTES
}

pub fn embed_byte(id: u32) -> u64 {
    EMBED + (id % EMBED_LOCKS) as u64
}

const MAGIC: u64 = 0x5153_514C_5348_0001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Shared,
    Exclusive,
}

/// A checkpoint a process reads: its sequence number and its directory. 0 is none.
#[repr(C)]
struct Pin {
    epoch: AtomicU64,
    dir: [AtomicU32; 4],
}

/// What one process says of itself.
#[repr(C)]
pub struct Slot {
    pub pid: AtomicU64,
    /// A process reads the pages of at most two checkpoints at once: the one its state was
    /// built from, and while it builds a state from a newer one, that one.
    pins: [Pin; 2],
    /// Bytes of log this process keeps for its replicas (the server).
    pub retain: AtomicU64,
    _pad: [u64; 4],
}

impl Slot {
    /// Pin checkpoint `epoch` in place `which`. The epoch is cleared first and set last, so
    /// that whoever reads it sees the directory that belongs to it (see `pins`).
    pub fn set(&self, which: usize, epoch: u64, dir: BlobRef) {
        let p = &self.pins[which];
        p.epoch.store(0, Ordering::SeqCst);
        for (slot, v) in p.dir.iter().zip([dir.page, dir.off, dir.len, dir.crc]) {
            slot.store(v, Ordering::Relaxed);
        }
        p.epoch.store(epoch, Ordering::SeqCst);
    }

    pub fn clear(&self, which: usize) {
        self.pins[which].epoch.store(0, Ordering::SeqCst);
    }

    pub fn clear_all(&self) {
        self.clear(0);
        self.clear(1);
        self.retain.store(0, Ordering::SeqCst);
    }

    /// The checkpoints pinned here, with their directories.
    pub fn pins(&self) -> Vec<(u64, BlobRef)> {
        let mut out = Vec::with_capacity(2);
        for p in &self.pins {
            loop {
                let e = p.epoch.load(Ordering::SeqCst);
                if e == 0 {
                    break;
                }
                let d: Vec<u32> = p.dir.iter().map(|x| x.load(Ordering::Relaxed)).collect();
                if p.epoch.load(Ordering::SeqCst) == e {
                    out.push((e, BlobRef { page: d[0], off: d[1], len: d[2], crc: d[3] }));
                    break;
                }
            }
        }
        out
    }
}

/// A line of processes waiting for TXN or COMMIT, served in the order they came: a ticket
/// from `next`, and the one whose turn it is in `now`. Without it a process that lets go of
/// the lock takes it again before any waiting one looks, and those can wait out their
/// timeout. A ticket whose holder is gone (its lock byte is free) is passed over.
#[repr(C)]
pub struct Queue {
    pub next: AtomicU64,
    pub now: AtomicU64,
}

/// The completed log segments that the processes keep readable for their replicas, at most.
pub const KEPT: usize = 256;

/// The memory the processes of one file share.
#[repr(C)]
pub struct Block {
    magic: AtomicU64,
    uuid: [AtomicU64; 2],
    token: AtomicU64,
    /// The newest commit that is durable: no process applies a frame beyond it.
    pub commit_csn: AtomicU64,
    /// The sequence number of the newest checkpoint that is durable.
    pub checkpoint_seq: AtomicU64,
    /// Changes whenever a process pins or unpins a checkpoint.
    pub slots_version: AtomicU64,
    /// Processes waiting for TXN or COMMIT: one that keeps them while it is alone lets them go.
    pub waiting: AtomicU64,
    /// Processes that have the file open (a hint: one that died is still counted).
    pub members: AtomicU64,
    /// Changes at every commit and checkpoint published.
    pub wake: AtomicU64,
    /// The process that holds TXN, 0 when nobody does: one that finds another's there as it
    /// takes TXN knows that process died with it, perhaps with its commit written and not
    /// published.
    pub txn_owner: AtomicU64,
    /// The lines for TXN and COMMIT.
    pub queues: [Queue; 2],
    /// The process that holds REPLICA (a replica), 0 for none: the others do not write.
    pub replica: AtomicU64,
    /// The completed log segments the last checkpoint left in use for the replicas of
    /// whoever asked (`Slot::retain`), as page << 32 | pages: every writer keeps out of them,
    /// although the directory shows them free. `kept_len` of them.
    pub kept: [AtomicU64; KEPT],
    pub kept_len: AtomicU64,
    pub slots: [Slot; SLOTS],
}

impl Block {
    /// Make the block new for a file nobody else has open.
    pub fn init(&self, uuid: [u8; 16], token: u64) {
        self.magic.store(0, Ordering::SeqCst);
        for s in &self.slots {
            s.pid.store(0, Ordering::Relaxed);
            s.clear_all();
        }
        self.uuid[0].store(u64::from_le_bytes(uuid[..8].try_into().unwrap()), Ordering::Relaxed);
        self.uuid[1].store(u64::from_le_bytes(uuid[8..].try_into().unwrap()), Ordering::Relaxed);
        self.token.store(token, Ordering::Relaxed);
        for a in [&self.commit_csn, &self.checkpoint_seq, &self.slots_version, &self.waiting, &self.members, &self.wake, &self.txn_owner, &self.queues[0].next, &self.queues[0].now, &self.queues[1].next, &self.queues[1].now, &self.replica, &self.kept_len] {
            a.store(0, Ordering::Relaxed);
        }
        self.magic.store(MAGIC, Ordering::SeqCst);
    }

    /// Whether the block is the one made for this file (its token is checked apart).
    pub fn made_for(&self, uuid: [u8; 16]) -> bool {
        self.magic.load(Ordering::SeqCst) == MAGIC && self.uuid[0].load(Ordering::Relaxed) == u64::from_le_bytes(uuid[..8].try_into().unwrap()) && self.uuid[1].load(Ordering::Relaxed) == u64::from_le_bytes(uuid[8..].try_into().unwrap())
    }

    pub fn token(&self) -> u64 {
        self.token.load(Ordering::SeqCst)
    }

    pub fn publish_commit(&self, csn: u64) {
        self.commit_csn.fetch_max(csn, Ordering::SeqCst);
        self.wake.fetch_add(1, Ordering::SeqCst);
    }

    pub fn publish_checkpoint(&self, seq: u64) {
        self.checkpoint_seq.fetch_max(seq, Ordering::SeqCst);
        self.wake.fetch_add(1, Ordering::SeqCst);
    }

    pub fn pins_changed(&self) {
        self.slots_version.fetch_add(1, Ordering::SeqCst);
    }

    /// The segments kept for replicas (see `kept`).
    pub fn kept(&self) -> Vec<(u32, u32)> {
        let n = (self.kept_len.load(Ordering::SeqCst) as usize).min(KEPT);
        self.kept[..n].iter().map(|k| k.load(Ordering::SeqCst)).map(|k| ((k >> 32) as u32, k as u32)).collect()
    }

    pub fn set_kept(&self, kept: &[(u32, u32)]) {
        let n = kept.len().min(KEPT);
        for (slot, (page, pages)) in self.kept.iter().zip(&kept[..n]) {
            slot.store((*page as u64) << 32 | *pages as u64, Ordering::SeqCst);
        }
        self.kept_len.store(n as u64, Ordering::SeqCst);
        // the pages they free are free for writers to take once nobody pins them
        self.pins_changed();
    }
}

/// Locks and the shared block, for one process.
pub trait Coord: Send + Sync {
    /// Take lock byte `byte` (from `BASE`) without waiting: false when another holds it so
    /// that it cannot be had in `mode`.
    fn try_lock(&self, byte: u64, mode: Mode) -> io::Result<bool>;
    fn unlock(&self, byte: u64) -> io::Result<()>;
    /// Find the shared block by its name. Called with INIT held, before the block is first
    /// looked at: where the last process to close takes the name away (POSIX), a block
    /// found before INIT may be the one of a process that was closing then, which no later
    /// process finds by that name.
    fn attach(&self) -> io::Result<()> {
        Ok(())
    }
    fn block(&self) -> &Block;
    /// This process, as the slots record it.
    fn pid(&self) -> u64;
    /// Sleep until another process may have done something worth looking at again, or until
    /// `timeout` has passed.
    fn wait(&self, timeout: Duration) {
        std::thread::sleep(timeout);
    }
    /// The last process lets go of the file: the block's name goes too, where it would
    /// otherwise outlive every process (POSIX).
    fn forget(&self) {}
    /// Whether the process is there to act (a simulated one that was killed is not: its
    /// threads still run, where a real process's end with it).
    fn alive(&self) -> bool {
        true
    }
}

/// Take `byte` in `mode`, trying again until `deadline`. False if it could not be had by then.
pub fn lock_until(c: &dyn Coord, byte: u64, mode: Mode, deadline: Instant) -> io::Result<bool> {
    let mut pause = Duration::from_micros(50);
    loop {
        if c.try_lock(byte, mode)? {
            return Ok(true);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        c.wait(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(2));
    }
}

/// Hold the token's bits as shared locks, for as long as the process has the file open.
pub fn hold_token(c: &dyn Coord, token: u64) -> io::Result<()> {
    for i in 0..TOKEN_BITS {
        if token >> i & 1 == 1 && !c.try_lock(TOKEN + i as u64, Mode::Shared)? {
            return Err(io::Error::other("a token lock could not be taken"));
        }
    }
    Ok(())
}

/// Whether the processes that hold the file hold the token the block says: the block is
/// theirs. A process in another container or Windows session finds a block of its own under
/// the same name, which no one else shares.
pub fn token_matches(c: &dyn Coord, token: u64) -> io::Result<bool> {
    for i in 0..TOKEN_BITS {
        let byte = TOKEN + i as u64;
        let free = c.try_lock(byte, Mode::Exclusive)?;
        if free {
            c.unlock(byte)?;
        }
        if free == (token >> i & 1 == 1) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn release_token(c: &dyn Coord, token: u64) {
    for i in 0..TOKEN_BITS {
        if token >> i & 1 == 1 {
            let _ = c.unlock(TOKEN + i as u64);
        }
    }
}

/// A token for a new block: different from the one before, with some bits set.
pub fn new_token() -> u64 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut s = t ^ (std::process::id() as u64) << 20;
    let mut z = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    s = z ^ (z >> 31);
    (s & ((1 << TOKEN_BITS) - 1)) | 1
}

// ---- the simulation ----

enum Held {
    Exclusive(u64),
    Shared(Vec<u64>),
}

/// The machine of a simulation: its lock table and its shared block. Each simulated process
/// has a `SimCoord` of it.
pub struct SimWorld {
    /// The block its name leads to now. As on POSIX, the last process to close takes the
    /// name away (`forget`): who has the block keeps it, and the next one to look for the
    /// name finds a new block.
    named: Mutex<Arc<Block>>,
    locks: Mutex<std::collections::HashMap<u64, Held>>,
    changed: Condvar,
    next: AtomicU64,
}

impl SimWorld {
    pub fn new() -> Arc<SimWorld> {
        Arc::new(SimWorld { named: Mutex::new(Self::new_block()), locks: Mutex::new(Default::default()), changed: Condvar::new(), next: AtomicU64::new(1) })
    }

    fn new_block() -> Arc<Block> {
        // SAFETY: every field of a block is an atomic integer, for which zero is a value
        Arc::from(unsafe { Box::<Block>::new_zeroed().assume_init() })
    }

    /// A process of this machine.
    pub fn process(self: &Arc<Self>) -> Arc<SimCoord> {
        Arc::new(SimCoord { world: self.clone(), id: self.next.fetch_add(1, Ordering::Relaxed), dead: std::sync::atomic::AtomicBool::new(false), block: std::sync::OnceLock::new() })
    }

    /// The machine went down: every lock and the shared memory are gone.
    pub fn crash(&self) {
        self.locks.lock().unwrap().clear();
        *self.named.lock().unwrap() = Self::new_block();
        self.changed.notify_all();
    }
}

pub struct SimCoord {
    world: Arc<SimWorld>,
    id: u64,
    dead: std::sync::atomic::AtomicBool,
    /// The block this process found by its name (`attach`).
    block: std::sync::OnceLock<Arc<Block>>,
}

impl SimCoord {
    /// The process is killed: its locks go, its slot stays as it left it.
    pub fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        let mut g = self.world.locks.lock().unwrap();
        g.retain(|_, h| match h {
            Held::Exclusive(o) => *o != self.id,
            Held::Shared(v) => {
                v.retain(|o| *o != self.id);
                !v.is_empty()
            }
        });
        self.world.changed.notify_all();
    }

    fn alive(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(io::Error::other("the simulated process was killed"));
        }
        Ok(())
    }
}

impl Coord for SimCoord {
    fn try_lock(&self, byte: u64, mode: Mode) -> io::Result<bool> {
        self.alive()?;
        let mut g = self.world.locks.lock().unwrap();
        let taken = match (g.get_mut(&byte), mode) {
            (None, Mode::Exclusive) => {
                g.insert(byte, Held::Exclusive(self.id));
                true
            }
            (None, Mode::Shared) => {
                g.insert(byte, Held::Shared(vec![self.id]));
                true
            }
            (Some(Held::Shared(v)), Mode::Shared) => {
                if !v.contains(&self.id) {
                    v.push(self.id);
                }
                true
            }
            // a process may take what it holds alone in the other mode (as with fcntl)
            (Some(Held::Shared(v)), Mode::Exclusive) if v == &[self.id] => {
                g.insert(byte, Held::Exclusive(self.id));
                true
            }
            (Some(Held::Exclusive(o)), _) if *o == self.id => {
                if mode == Mode::Shared {
                    g.insert(byte, Held::Shared(vec![self.id]));
                }
                true
            }
            _ => false,
        };
        Ok(taken)
    }

    fn unlock(&self, byte: u64) -> io::Result<()> {
        let mut g = self.world.locks.lock().unwrap();
        let gone = match g.get_mut(&byte) {
            Some(Held::Exclusive(o)) => *o == self.id,
            Some(Held::Shared(v)) => {
                v.retain(|o| *o != self.id);
                v.is_empty()
            }
            None => false,
        };
        if gone {
            g.remove(&byte);
        }
        self.world.changed.notify_all();
        Ok(())
    }

    fn attach(&self) -> io::Result<()> {
        self.block.get_or_init(|| self.world.named.lock().unwrap().clone());
        Ok(())
    }

    fn block(&self) -> &Block {
        self.block.get().expect("the shared block is looked at before the file's INIT lock was taken for it")
    }

    fn pid(&self) -> u64 {
        self.id
    }

    fn forget(&self) {
        *self.world.named.lock().unwrap() = SimWorld::new_block();
    }

    fn alive(&self) -> bool {
        !self.dead.load(Ordering::SeqCst)
    }

    fn wait(&self, timeout: Duration) {
        let g = self.world.locks.lock().unwrap();
        drop(self.world.changed.wait_timeout(g, timeout).unwrap());
    }
}

// ---- the operating system's ----

/// Whether the file lies on a network file system, where locks and shared memory do not
/// reach every machine that may open it: such a file is opened by one process at a time.
pub fn remote(file: &std::fs::File) -> bool {
    os::remote(file)
}

pub use os::OsCoord;

/// A process opening the file read-only on Unix: READER is held through `file` from now on,
/// and false if a process that shares the file for writing has it open.
#[cfg(all(unix, target_pointer_width = "64"))]
pub fn hold_reader(file: &std::fs::File) -> io::Result<bool> {
    os::hold_reader(file)
}

/// Whether a lock on the whole file is held (`flock`), asked of a byte nobody locks.
/// Used on macOS, where taking a shared `flock` just to look would fail against another
/// process's exclusive byte lock.
#[cfg(target_os = "macos")]
pub fn whole_file_lock_held(file: &std::fs::File) -> io::Result<bool> {
    os::whole_file_lock_held(file)
}

/// Every file this process has open with an `OsCoord`, by identity: a file is opened once
/// per process (a second opener there shares the first one's `Database`, as the bindings do).
static OPEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Claim the file's identity for this process; false if it is open here already.
fn claim(identity: (u64, u64)) -> bool {
    let mut open = OPEN.lock().unwrap();
    if open.contains(&identity) {
        return false;
    }
    open.push(identity);
    true
}

fn unclaim(identity: (u64, u64)) {
    OPEN.lock().unwrap().retain(|i| *i != identity);
}

fn busy_here(path: &std::path::Path) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, format!("{} is already open in this process, by another Database object; open it once and share that one", path.display()))
}

#[cfg(windows)]
mod os {
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_LOCK_VIOLATION, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FileRemoteProtocolInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, LockFileEx, UnlockFileEx, BY_HANDLE_FILE_INFORMATION, FILE_REMOTE_PROTOCOL_INFO, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    use super::{Block, Coord, Mode, BASE};

    pub fn remote(file: &File) -> bool {
        let mut info: FILE_REMOTE_PROTOCOL_INFO = Default::default();
        // SAFETY: the buffer is the structure the call fills, with its size
        unsafe { GetFileInformationByHandleEx(file.as_raw_handle() as HANDLE, FileRemoteProtocolInfo, &mut info as *mut _ as *mut _, std::mem::size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32) != 0 }
    }

    /// Locks through a handle of its own on the file, the shared block through a named
    /// mapping of the paging file (it lives while any process has it mapped).
    pub struct OsCoord {
        file: File,
        mapping: HANDLE,
        view: *mut Block,
        identity: (u64, u64),
    }

    // SAFETY: the view is shared memory of atomics; the handles may be used from any thread
    unsafe impl Send for OsCoord {}
    unsafe impl Sync for OsCoord {}

    impl OsCoord {
        pub fn open(path: &Path) -> io::Result<OsCoord> {
            const SHARE_ALL: u32 = 1 | 2 | 4;
            let file = std::fs::OpenOptions::new().read(true).write(true).share_mode(SHARE_ALL).open(path)?;
            let mut info: BY_HANDLE_FILE_INFORMATION = Default::default();
            // SAFETY: a valid handle and the structure the call fills
            if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let identity = (info.dwVolumeSerialNumber as u64, (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64);
            if !super::claim(identity) {
                return Err(super::busy_here(path));
            }
            let name: Vec<u16> = format!("Local\\qsql-{:08x}-{:016x}", identity.0, identity.1).encode_utf16().chain([0]).collect();
            let size = std::mem::size_of::<Block>();
            // SAFETY: a mapping of the paging file under a name, its size, no inheritance
            let mapping = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, size as u32, name.as_ptr()) };
            if mapping.is_null() {
                let e = io::Error::last_os_error();
                super::unclaim(identity);
                return Err(e);
            }
            // SAFETY: a view of all of the mapping just made
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size) }.Value as *mut Block;
            if view.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: the handle was made above
                unsafe { CloseHandle(mapping) };
                super::unclaim(identity);
                return Err(e);
            }
            Ok(OsCoord { file, mapping, view, identity })
        }

        /// The file's identity: (volume, file index).
        pub fn identity(&self) -> (u64, u64) {
            self.identity
        }

        fn overlapped(byte: u64) -> OVERLAPPED {
            let at = BASE + byte;
            let mut ov: OVERLAPPED = Default::default();
            ov.Anonymous.Anonymous.Offset = at as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
            ov
        }
    }

    impl Coord for OsCoord {
        fn try_lock(&self, byte: u64, mode: Mode) -> io::Result<bool> {
            let mut ov = Self::overlapped(byte);
            let flags = LOCKFILE_FAIL_IMMEDIATELY | if mode == Mode::Exclusive { LOCKFILE_EXCLUSIVE_LOCK } else { 0 };
            // SAFETY: a valid handle; the call returns at once and is done with `ov` then
            if unsafe { LockFileEx(self.file.as_raw_handle() as HANDLE, flags, 0, 1, 0, &mut ov) } != 0 {
                return Ok(true);
            }
            // SAFETY: reads this thread's last error
            match unsafe { GetLastError() } {
                ERROR_LOCK_VIOLATION => Ok(false),
                e => Err(io::Error::from_raw_os_error(e as i32)),
            }
        }

        fn unlock(&self, byte: u64) -> io::Result<()> {
            let mut ov = Self::overlapped(byte);
            // SAFETY: as above; a byte that is not locked fails, which changes nothing
            unsafe { UnlockFileEx(self.file.as_raw_handle() as HANDLE, 0, 1, 0, &mut ov) };
            Ok(())
        }

        fn block(&self) -> &Block {
            // SAFETY: the view lives as long as self and holds a block
            unsafe { &*self.view }
        }

        fn pid(&self) -> u64 {
            std::process::id() as u64
        }
    }

    impl Drop for OsCoord {
        fn drop(&mut self) {
            // SAFETY: the view and the mapping were made in `open` and are not used after this
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as *mut _ });
                CloseHandle(self.mapping);
            }
            super::unclaim(self.identity);
            // the file handle closes after this, and every lock taken through it goes with it
        }
    }
}

#[cfg(all(unix, target_pointer_width = "64"))]
mod os {
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    use super::{Block, Coord, Mode, BASE};

    /// How long a process waits for a new block to get its length from another one that
    /// found it at the same moment (see `open_shared`).
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const SIZED_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

    // the kinds of a lock, as numbers of one type: `c_short` on macOS and the BSDs, `c_int`
    // on Linux
    #[allow(clippy::unnecessary_cast)]
    const RDLCK: libc::c_int = libc::F_RDLCK as libc::c_int;
    #[allow(clippy::unnecessary_cast)]
    const WRLCK: libc::c_int = libc::F_WRLCK as libc::c_int;
    #[allow(clippy::unnecessary_cast)]
    const UNLCK: libc::c_int = libc::F_UNLCK as libc::c_int;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn remote(file: &File) -> bool {
        // SAFETY: a zeroed statfs is a valid buffer for the call to fill
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor and buffer
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) } != 0 {
            return false;
        }
        // NFS, SMB, CIFS, SMB2, FUSE, 9P, Ceph, AFS, Coda, NCP, Lustre, GlusterFS-like FUSE
        const REMOTE: [u64; 11] = [0x6969, 0x517B, 0xFF53_4D42, 0xFE53_4D42, 0x6573_5546, 0x0102_1997, 0x00C3_6400, 0x5346_414F, 0x7375_7245, 0x564C, 0x0BD0_0BD0];
        REMOTE.contains(&(s.f_type as u64 & 0xFFFF_FFFF))
    }

    #[cfg(target_os = "macos")]
    pub fn remote(file: &File) -> bool {
        // SAFETY: as above
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: as above
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) } != 0 {
            return false;
        }
        s.f_flags & libc::MNT_LOCAL as u32 == 0
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    pub fn remote(_file: &File) -> bool {
        true
    }

    /// Locks are taken through a descriptor of its own: open file description locks on
    /// Linux and macOS (they belong to the descriptor, not the process, and a fork does not
    /// share them), classic fcntl locks elsewhere (they belong to the process, and every
    /// close of any descriptor of the file by this process drops them all: the descriptors
    /// are kept until the database closes). The shared block is a POSIX shared memory object,
    /// found by its name once INIT is held (`attach`): the last process to close takes the
    /// name away under INIT, so the block a name leads to under INIT is the one the
    /// processes that have the file share, or a new one when there are none.
    pub struct OsCoord {
        file: File,
        /// Null until `attach`.
        view: AtomicPtr<Block>,
        len: usize,
        name: String,
        /// Whoever may write the database may share its block.
        mode: u32,
        identity: (u64, u64),
        /// The kernel has no open file description locks (before Linux 3.15).
        classic: AtomicBool,
    }

    // SAFETY: as on Windows
    unsafe impl Send for OsCoord {}
    unsafe impl Sync for OsCoord {}

    impl OsCoord {
        pub fn open(path: &Path) -> io::Result<OsCoord> {
            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open(path)?;
            let meta = file.metadata()?;
            let identity = (meta.dev(), meta.ino());
            if !super::claim(identity) {
                return Err(super::busy_here(path));
            }
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for b in identity.0.to_le_bytes().iter().chain(identity.1.to_le_bytes().iter()) {
                h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
            }
            let name = format!("qsql-{h:016x}");
            let len = std::mem::size_of::<Block>();
            let mode = meta.mode() & 0o666;
            Ok(OsCoord { file, view: AtomicPtr::new(std::ptr::null_mut()), len, name, mode, identity, classic: AtomicBool::new(cfg!(not(any(target_os = "linux", target_os = "android", target_os = "macos")))) })
        }

        /// The file's identity: (device, inode).
        pub fn identity(&self) -> (u64, u64) {
            self.identity
        }

        fn fcntl(&self, byte: u64, kind: libc::c_int) -> io::Result<bool> {
            loop {
                // SAFETY: a zeroed flock is valid; the fields the call reads are set below
                let mut fl: libc::flock = unsafe { std::mem::zeroed() };
                fl.l_type = kind as _;
                fl.l_whence = libc::SEEK_SET as _;
                fl.l_start = (BASE + byte) as libc::off_t;
                fl.l_len = 1;
                let classic = self.classic.load(Ordering::Relaxed);
                #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
                let cmd = if classic { libc::F_SETLK } else { libc::F_OFD_SETLK };
                #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
                let cmd = libc::F_SETLK;
                // SAFETY: a valid descriptor and lock description
                if unsafe { libc::fcntl(self.file.as_raw_fd(), cmd, &fl) } == 0 {
                    return Ok(true);
                }
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EAGAIN) | Some(libc::EACCES) => return Ok(false),
                    Some(libc::EINTR) => continue,
                    // a kernel without open file description locks
                    Some(libc::EINVAL) if !classic => self.classic.store(true, Ordering::Relaxed),
                    _ => return Err(e),
                }
            }
        }
    }

    /// The block of that name, mapped: a new one when there is none.
    fn map_shared(name: &str, mode: u32, len: usize) -> io::Result<*mut Block> {
        let shm = open_shared(name, mode, len)?;
        // SAFETY: a shared mapping of the whole object, which is `len` long
        let view = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, shm.as_raw_fd(), 0) };
        if view == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // (the mapping stays after its descriptor is closed)
        Ok(view as *mut Block)
    }

    /// Take the name away: whoever has the block mapped keeps it, and the next one to ask
    /// for the name gets a new block.
    fn unlink_shared(name: &str) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let _ = std::fs::remove_file(format!("/dev/shm/{name}"));
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let c = std::ffi::CString::new(format!("/{name}")).unwrap();
            // SAFETY: a valid name
            unsafe { libc::shm_unlink(c.as_ptr()) };
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn open_shared(name: &str, mode: u32, len: usize) -> io::Result<File> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // what shm_open does with glibc and musl, without depending on either
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).mode(mode).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(format!("/dev/shm/{name}"))?;
        // the umask is not to narrow who may share it
        let _ = f.set_permissions(std::fs::Permissions::from_mode(mode));
        if f.metadata()?.len() < len as u64 {
            f.set_len(len as u64)?;
        }
        Ok(f)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn open_shared(name: &str, mode: u32, len: usize) -> io::Result<File> {
        use std::os::unix::io::FromRawFd;
        let c = std::ffi::CString::new(format!("/{name}")).unwrap();
        // SAFETY: a valid name; the descriptor is owned by the File made of it
        let fd = unsafe { libc::shm_open(c.as_ptr(), libc::O_RDWR | libc::O_CREAT, mode as libc::c_uint) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just opened and is not used elsewhere
        let f = unsafe { File::from_raw_fd(fd) };
        // SAFETY: fchmod of a valid descriptor
        unsafe { libc::fchmod(fd, mode as libc::mode_t) };
        // An object's length is set once on macOS, and of those that find a new object at
        // the same moment one sets it: the others are refused (EINVAL) from the moment it
        // begins, and the object shows its length, and can be mapped, when it is done.
        let until = std::time::Instant::now() + SIZED_WITHIN;
        while f.metadata()?.len() < len as u64 {
            match f.set_len(len as u64) {
                Ok(()) => break,
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_micros(200)),
                Err(e) => return Err(e),
            }
        }
        Ok(f)
    }

    pub fn hold_reader(file: &File) -> io::Result<bool> {
        let lock = |cmd: libc::c_int, kind: libc::c_int, byte: u64| -> io::Result<libc::flock> {
            // SAFETY: as in `OsCoord::fcntl`
            let mut fl: libc::flock = unsafe { std::mem::zeroed() };
            fl.l_type = kind as _;
            fl.l_whence = libc::SEEK_SET as _;
            fl.l_start = (BASE + byte) as libc::off_t;
            fl.l_len = 1;
            // SAFETY: a valid descriptor and lock description
            if unsafe { libc::fcntl(file.as_raw_fd(), cmd, &mut fl) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(fl)
        };
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        let (set, get) = (libc::F_OFD_SETLK, libc::F_OFD_GETLK);
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        let (set, get) = (libc::F_SETLK, libc::F_GETLK);
        let held = match lock(set, RDLCK, super::READER) {
            Ok(_) => true,
            Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN) | Some(libc::EACCES)) => return Ok(false),
            // a kernel without open file description locks
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => false,
            Err(e) => return Err(e),
        };
        let (set, get) = if held { (set, get) } else { (libc::F_SETLK, libc::F_GETLK) };
        if !held {
            lock(set, RDLCK, super::READER)?;
        }
        // On macOS the caller already holds a shared `flock`. Asking whether PRESENT could
        // be write-locked would see that `flock` (reported as a read lock, pid -1) even
        // when nobody else has the file. A writer holds INIT or its slot exclusively from
        // open to close, and that exclusive byte lock stands against the reader's `flock`.
        #[cfg(target_os = "macos")]
        {
            let _ = get;
            return Ok(true);
        }
        #[cfg(not(target_os = "macos"))]
        {
            // (a descriptor opened for reading may ask whether a write lock could be had)
            let fl = lock(get, WRLCK, super::PRESENT)?;
            Ok(fl.l_type as libc::c_int == UNLCK)
        }
    }

    /// Whether a `flock` is held on the file: `LOOK` is never locked by a process that
    /// shares the file, so a write lock refused there is the whole-file lock.
    #[cfg(target_os = "macos")]
    pub fn whole_file_lock_held(file: &File) -> io::Result<bool> {
        loop {
            // SAFETY: a zeroed flock is valid; the fields the call reads are set below
            let mut fl: libc::flock = unsafe { std::mem::zeroed() };
            fl.l_type = WRLCK as _;
            fl.l_whence = libc::SEEK_SET as _;
            fl.l_start = (BASE + super::LOOK) as libc::off_t;
            fl.l_len = 1;
            // SAFETY: a valid descriptor and lock description
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl) } == 0 {
                return Ok(fl.l_type as libc::c_int != UNLCK);
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
    }

    impl Coord for OsCoord {
        fn try_lock(&self, byte: u64, mode: Mode) -> io::Result<bool> {
            self.fcntl(byte, if mode == Mode::Exclusive { WRLCK } else { RDLCK })
        }

        fn unlock(&self, byte: u64) -> io::Result<()> {
            self.fcntl(byte, UNLCK).map(|_| ())
        }

        fn attach(&self) -> io::Result<()> {
            if !self.view.load(Ordering::Acquire).is_null() {
                return Ok(());
            }
            let view = map_shared(&self.name, self.mode, self.len)?;
            if self.view.compare_exchange(std::ptr::null_mut(), view, Ordering::AcqRel, Ordering::Acquire).is_err() {
                // (another thread of the opener was here first)
                // SAFETY: the mapping just made, which nobody else has seen
                unsafe { libc::munmap(view as *mut _, self.len) };
            }
            Ok(())
        }

        fn block(&self) -> &Block {
            let view = self.view.load(Ordering::Acquire);
            assert!(!view.is_null(), "the shared block is looked at before the file's INIT lock was taken for it");
            // SAFETY: as on Windows
            unsafe { &*view }
        }

        fn pid(&self) -> u64 {
            std::process::id() as u64
        }

        fn forget(&self) {
            unlink_shared(&self.name);
        }
    }

    impl Drop for OsCoord {
        fn drop(&mut self) {
            let view = *self.view.get_mut();
            if !view.is_null() {
                // SAFETY: the mapping made in `attach`, not used after this
                unsafe { libc::munmap(view as *mut _, self.len) };
            }
            super::unclaim(self.identity);
        }
    }

    #[cfg(test)]
    mod tests {
        /// Threads that ask for a new block at the same moment all get it, and it is one
        /// block. (On macOS one of them gives the object its length, and the others used
        /// to end there with "Invalid argument".)
        #[test]
        fn a_new_block_asked_for_by_several_at_once_is_one_block() {
            let len = std::mem::size_of::<super::Block>();
            for round in 0..300u64 {
                let name = format!("qsql-t{}-{round}", std::process::id());
                let start = std::sync::Barrier::new(8);
                let views: Vec<usize> = std::thread::scope(|s| {
                    let asking: Vec<_> = (0..8)
                        .map(|_| {
                            s.spawn(|| {
                                start.wait();
                                super::map_shared(&name, 0o600, len).map(|v| v as usize)
                            })
                        })
                        .collect();
                    asking.into_iter().map(|h| h.join().unwrap().unwrap_or_else(|e| panic!("round {round}: {e}"))).collect()
                });
                super::unlink_shared(&name);
                // what one writes the others read
                // SAFETY: mappings of `len` bytes made above, used by this thread alone
                unsafe {
                    (views[0] as *mut u64).write_volatile(round + 1);
                    for v in &views {
                        assert_eq!((*v as *const u64).read_volatile(), round + 1, "round {round}");
                    }
                    for v in views {
                        libc::munmap(v as *mut _, len);
                    }
                }
            }
        }
    }
}

/// Elsewhere a file is one process's at a time, as before.
#[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
mod os {
    use std::io;
    use std::path::Path;

    use super::{Block, Coord, Mode};

    pub fn remote(_file: &std::fs::File) -> bool {
        true
    }

    pub enum OsCoord {}

    impl OsCoord {
        pub fn open(_path: &Path) -> io::Result<OsCoord> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "processes cannot share a file on this platform"))
        }
    }

    impl Coord for OsCoord {
        fn try_lock(&self, _byte: u64, _mode: Mode) -> io::Result<bool> {
            match *self {}
        }
        fn unlock(&self, _byte: u64) -> io::Result<()> {
            match *self {}
        }
        fn block(&self) -> &Block {
            match *self {}
        }
        fn pid(&self) -> u64 {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_locks_conflict_between_processes_and_go_with_a_killed_one() {
        let world = SimWorld::new();
        let (a, b) = (world.process(), world.process());
        assert!(a.try_lock(PRESENT, Mode::Shared).unwrap());
        assert!(b.try_lock(PRESENT, Mode::Shared).unwrap());
        assert!(!a.try_lock(PRESENT, Mode::Exclusive).unwrap());
        assert!(a.try_lock(TXN, Mode::Exclusive).unwrap());
        assert!(!b.try_lock(TXN, Mode::Exclusive).unwrap());
        assert!(!b.try_lock(TXN, Mode::Shared).unwrap());
        a.kill();
        assert!(b.try_lock(TXN, Mode::Exclusive).unwrap());
        assert!(b.try_lock(PRESENT, Mode::Exclusive).unwrap(), "alone now");
        assert!(a.try_lock(INIT, Mode::Exclusive).is_err(), "a killed process does nothing more");
    }

    #[test]
    fn a_pin_is_read_whole() {
        let world = SimWorld::new();
        let block = world.process();
        block.attach().unwrap();
        let slot = &block.block().slots[3];
        assert!(slot.pins().is_empty());
        let dir = BlobRef { page: 7, off: 0, len: 100, crc: 9 };
        slot.set(1, 12, dir);
        assert_eq!(slot.pins(), vec![(12, dir)]);
        slot.set(0, 13, BlobRef { page: 8, ..dir });
        assert_eq!(slot.pins().len(), 2);
        slot.clear_all();
        assert!(slot.pins().is_empty());
    }

    #[test]
    fn a_token_is_seen_by_who_shares_it_and_not_by_another() {
        let world = SimWorld::new();
        let (a, b) = (world.process(), world.process());
        let t = new_token();
        hold_token(&*a, t).unwrap();
        assert!(token_matches(&*b, t).unwrap());
        assert!(!token_matches(&*b, t ^ 2).unwrap());
        release_token(&*a, t);
        assert!(!token_matches(&*b, t).unwrap(), "nobody holds it");
    }

    /// The operating system's locks at offsets near 2^62, through two handles of one
    /// process (on Windows and with open file description locks a lock belongs to the
    /// handle, so two of them conflict as two processes would).
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn os_locks_beyond_the_end_of_the_file() {
        let dir = tempfile_dir();
        let path = dir.join("locks.qsql");
        std::fs::write(&path, b"data").unwrap();
        let a = OsCoord::open(&path).unwrap();
        assert!(OsCoord::open(&path).is_err(), "one opener per process");
        // a second handle of this process, as another process would have one
        unclaim(a.identity());
        let b = OsCoord::open(&path).unwrap();
        a.attach().unwrap();
        b.attach().unwrap();
        assert!(a.try_lock(PRESENT, Mode::Shared).unwrap());
        assert!(b.try_lock(PRESENT, Mode::Shared).unwrap());
        assert!(!b.try_lock(PRESENT, Mode::Exclusive).unwrap());
        assert!(a.try_lock(slot_byte(SLOTS - 1), Mode::Exclusive).unwrap());
        assert!(!b.try_lock(slot_byte(SLOTS - 1), Mode::Exclusive).unwrap());
        a.unlock(slot_byte(SLOTS - 1)).unwrap();
        assert!(b.try_lock(slot_byte(SLOTS - 1), Mode::Exclusive).unwrap());
        // the data is not locked: both read and write it
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
        // the shared block is one
        a.block().commit_csn.store(42, Ordering::SeqCst);
        assert_eq!(b.block().commit_csn.load(Ordering::SeqCst), 42);
        drop(a);
        // (on Windows a handle's own shared lock stands in the way of its exclusive one)
        b.unlock(PRESENT).unwrap();
        assert!(b.try_lock(PRESENT, Mode::Exclusive).unwrap(), "the first one's locks went with its handle");
        // a lock and an unlock: what a transaction pays without keeping its locks
        let n = 20_000;
        let t = Instant::now();
        for _ in 0..n {
            assert!(b.try_lock(TXN, Mode::Exclusive).unwrap());
            b.unlock(TXN).unwrap();
        }
        eprintln!("a lock and an unlock: {:.2} us", t.elapsed().as_secs_f64() * 1e6 / n as f64);
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("qsql-coord-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }
}

//! Positional I/O behind a trait, so the same store runs on a real file and on a deterministic
//! simulator whose "power loss" keeps, drops or tears each write that was not synced, in any
//! combination (spec AT-1 C2 without LazyFS).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// Reads past the end return zeros; writes past the end extend.
pub trait Io: Send + Sync {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()>;
    /// Make every write so far durable.
    fn sync(&self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    /// Cut the file to `len` bytes (it is longer). What lay beyond reads as zeros afterwards.
    fn truncate(&self, len: u64) -> io::Result<()>;
    /// Whether what is written here is gone when the database closes (`MemIo`): closing it
    /// then has nothing to save.
    fn in_memory(&self) -> bool {
        false
    }
    /// Whether writes are possible at all (not for a file opened read-only).
    fn writable(&self) -> bool {
        true
    }
}

pub struct FileIo {
    file: File,
    /// Opened for reading only (`open_read_only`): every write fails.
    read_only: bool,
}

/// A database file is one process's at a time (and one `Database` object's within it): two
/// writers that know nothing of each other would each write its own log and pages over the
/// other's. The second to open the file is refused (E13; before, nothing stopped it).
///
/// On Windows the file is opened so that nobody else can open it for writing; reading it (a
/// copy for a backup) stays possible. Elsewhere an advisory lock is taken, which other openers
/// of this engine respect and which a copy does not notice. Either ends with the process,
/// however it ends.
fn exclusive(options: &mut OpenOptions) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    #[cfg(not(windows))]
    let _ = options;
}

/// Whether an open or a lock failed because another holder has the file.
fn held_elsewhere(e: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    e.kind() == io::ErrorKind::WouldBlock || (cfg!(windows) && matches!(e.raw_os_error(), Some(32) | Some(33)))
}

fn busy(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!("{} is already open, in another process or by another Database object of this one. A database file has one opener at a time; several programs share one through qsql-server", path.display()),
    )
}

fn claim(path: &Path, opened: io::Result<File>) -> io::Result<File> {
    let file = opened.map_err(|e| if held_elsewhere(&e) { busy(path) } else { e })?;
    #[cfg(unix)]
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(busy(path)),
        // a file system without locks (some network mounts): open it as before
        Err(std::fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {}
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    Ok(file)
}

impl FileIo {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        exclusive(&mut options);
        let file = claim(path, options.open(path))?;
        // the new name is durable only once its directory is (where a directory can be synced)
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(FileIo { file, read_only: false })
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        exclusive(&mut options);
        Ok(FileIo { file: claim(path, options.open(path))?, read_only: false })
    }

    /// Open a file that other processes may have open at the same time (see `coord`, which
    /// keeps them from writing over each other). Versions before 0.15 open a file for one
    /// process only, and are kept out as they keep each other out: on Windows by the share
    /// mode they ask for, elsewhere by their lock on the whole file, which a shared lock
    /// held here stands against.
    pub fn open_shared(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        Self::shared(path, &mut options)
    }

    /// `create` for a file that other processes may open at the same time.
    pub fn create_shared(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        let io = Self::shared(path, &mut options)?;
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(io)
    }

    fn shared(path: &Path, options: &mut OpenOptions) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_ALL: u32 = 1 | 2 | 4;
            options.share_mode(FILE_SHARE_ALL);
        }
        let file = options.open(path).map_err(|e| if held_elsewhere(&e) { busy(path) } else { e })?;
        #[cfg(unix)]
        {
            // On macOS a shared `flock` stands against another process's exclusive byte
            // lock, so looking by taking one would refuse a second process that should
            // share the file. Asking whether an unused byte could be write-locked sees a
            // whole-file lock (an older version, an exclusive opener, a reader) and nothing
            // else.
            #[cfg(target_os = "macos")]
            match super::coord::whole_file_lock_held(&file) {
                Ok(false) => {}
                Ok(true) => return Err(busy(path)),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
                Err(e) => return Err(e),
            }
            #[cfg(not(target_os = "macos"))]
            match file.try_lock_shared() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Err(busy(path)),
                Err(std::fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(FileIo { file, read_only: false })
    }

    /// Whether the file lies on a network file system (see `coord::remote`).
    pub fn remote(&self) -> bool {
        super::coord::remote(&self.file)
    }

    /// Open a file to read it only. Openers that only read may share it (another process
    /// too); a writer may not, and neither may this one while a writer has it, since its
    /// pages could change under the reader. The file is never written: a write fails.
    pub fn open_read_only(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true);
        // others may read and delete, not write: the same share mode as a writer's
        exclusive(&mut options);
        let file = options.open(path).map_err(|e| if held_elsewhere(&e) { busy(path) } else { e })?;
        #[cfg(unix)]
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(busy(path)),
            Err(std::fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        // processes that share the file for writing hold a lock of their own, not the whole
        // file's (see `coord`)
        #[cfg(all(unix, target_pointer_width = "64"))]
        if !super::coord::hold_reader(&file).unwrap_or(true) {
            return Err(busy(path));
        }
        Ok(FileIo { file, read_only: true })
    }

    fn check_writable(&self) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the database was opened read-only"));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn read_once(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}

#[cfg(windows)]
fn write_once(f: &File, data: &[u8], off: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(f, data, off)
}

#[cfg(unix)]
fn read_once(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(unix)]
fn write_once(f: &File, data: &[u8], off: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, data, off)
}

impl Io for FileIo {
    fn read_at(&self, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            match read_once(&self.file, buf, off) {
                Ok(0) => {
                    buf.fill(0);
                    return Ok(());
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    off += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn write_at(&self, mut off: u64, mut data: &[u8]) -> io::Result<()> {
        self.check_writable()?;
        while !data.is_empty() {
            match write_once(&self.file, data, off) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "wrote nothing")),
                Ok(n) => {
                    data = &data[n..];
                    off += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        self.check_writable()?;
        self.file.sync_all()
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        self.check_writable()?;
        self.file.set_len(len)
    }

    fn writable(&self) -> bool {
        !self.read_only
    }
}

/// A database file that lives in memory only (`:memory:`), or a copy of one read into memory:
/// nothing reaches a disk, and it is gone when the database closes.
#[derive(Default)]
pub struct MemIo {
    data: RwLock<Vec<u8>>,
}

impl MemIo {
    pub fn new() -> Self {
        Self::default()
    }

    /// A file image to open, as `Core::backup` writes one.
    pub fn from_image(image: Vec<u8>) -> Self {
        MemIo { data: RwLock::new(image) }
    }
}

impl Io for MemIo {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let data = self.data.read().unwrap();
        let start = (off as usize).min(data.len());
        let n = (data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&data[start..start + n]);
        buf[n..].fill(0);
        Ok(())
    }

    fn write_at(&self, off: u64, bytes: &[u8]) -> io::Result<()> {
        let mut data = self.data.write().unwrap();
        let end = off as usize + bytes.len();
        if data.len() < end {
            data.resize(end, 0);
        }
        data[off as usize..end].copy_from_slice(bytes);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.data.read().unwrap().len() as u64)
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        let mut data = self.data.write().unwrap();
        data.truncate(len as usize);
        // a file cut short gives its memory back as well
        data.shrink_to(len as usize);
        Ok(())
    }

    fn in_memory(&self) -> bool {
        true
    }
}

/// Granularity at which a torn write lands: part of the sectors of one write, not the others.
const SECTOR: usize = 512;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimStats {
    pub writes: u64,
    pub syncs: u64,
    pub crashes: u64,
    /// Outcomes of the unsynced writes at the crashes so far.
    pub kept: u64,
    pub dropped: u64,
    pub torn: u64,
}

struct Sim {
    durable: Vec<u8>,
    /// Writes since the last sync, in order; the view a reader gets is `durable` with these
    /// applied, the state a crash leaves is `durable` with any subset (and any sectors) of them.
    pending: Vec<(u64, Vec<u8>)>,
    calls: u64,
    down: bool,
    stats: SimStats,
}

/// A file image in memory with the crash semantics above. `fail_after(n)` makes the n-th
/// following write or sync fail as a power loss; every call fails until `crash` is called,
/// which settles the unsynced writes and brings the "device" back up for the reopen.
pub struct SimIo {
    inner: Mutex<Sim>,
    fail_at: AtomicU64,
}

impl Default for SimIo {
    fn default() -> Self {
        Self::new()
    }
}

impl SimIo {
    pub fn new() -> Self {
        SimIo { inner: Mutex::new(Sim { durable: Vec::new(), pending: Vec::new(), calls: 0, down: false, stats: SimStats::default() }), fail_at: AtomicU64::new(u64::MAX) }
    }

    /// Schedule a power loss at the `n`-th write or sync from now (1 = the next one).
    pub fn fail_after(&self, n: u64) {
        let calls = self.inner.lock().unwrap().calls;
        self.fail_at.store(calls + n, Ordering::SeqCst);
    }

    pub fn is_down(&self) -> bool {
        self.inner.lock().unwrap().down
    }

    pub fn stats(&self) -> SimStats {
        self.inner.lock().unwrap().stats
    }

    /// Writes and syncs so far.
    pub fn calls(&self) -> u64 {
        self.inner.lock().unwrap().calls
    }

    /// The durable image (what a copy of the file would hold), unsynced writes excluded.
    pub fn image(&self) -> Vec<u8> {
        self.inner.lock().unwrap().durable.clone()
    }

    /// A device holding a copy of an image.
    pub fn from_image(image: Vec<u8>) -> Self {
        let io = SimIo::new();
        io.inner.lock().unwrap().durable = image;
        io
    }

    /// Settle the unsynced writes the way a power loss would: each one, in order, is kept
    /// whole, dropped, or torn (a random subset of its sectors lands), chosen from `seed`.
    /// Then the device is up again.
    pub fn crash(&self, seed: u64) -> SimStats {
        let mut g = self.inner.lock().unwrap();
        let mut rng = seed ^ 0xC2A5_DE11_0000_0000 ^ g.calls;
        let pending = std::mem::take(&mut g.pending);
        for (off, data) in pending {
            match splitmix(&mut rng) % 10 {
                0..=3 => {
                    Self::land(&mut g.durable, off, &data);
                    g.stats.kept += 1;
                }
                4..=6 => {
                    g.stats.dropped += 1;
                }
                _ => {
                    let sectors = data.len().div_ceil(SECTOR);
                    let mut any = false;
                    for s in 0..sectors {
                        if splitmix(&mut rng) % 2 == 0 {
                            let (a, b) = (s * SECTOR, ((s + 1) * SECTOR).min(data.len()));
                            Self::land(&mut g.durable, off + a as u64, &data[a..b]);
                            any = true;
                        }
                    }
                    if any {
                        g.stats.torn += 1;
                    } else {
                        g.stats.dropped += 1;
                    }
                }
            }
        }
        g.down = false;
        g.stats.crashes += 1;
        self.fail_at.store(u64::MAX, Ordering::SeqCst);
        g.stats
    }

    fn land(durable: &mut Vec<u8>, off: u64, data: &[u8]) {
        let end = off as usize + data.len();
        if durable.len() < end {
            durable.resize(end, 0);
        }
        durable[off as usize..end].copy_from_slice(data);
    }

    fn power(&self, g: &mut Sim) -> io::Result<()> {
        if g.down {
            return Err(io::Error::other("simulated power loss"));
        }
        g.calls += 1;
        if g.calls >= self.fail_at.load(Ordering::SeqCst) {
            g.down = true;
            return Err(io::Error::other("simulated power loss"));
        }
        Ok(())
    }
}

impl Io for SimIo {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let g = self.inner.lock().unwrap();
        if g.down {
            return Err(io::Error::other("simulated power loss"));
        }
        buf.fill(0);
        let (start, end) = (off as usize, off as usize + buf.len());
        if start < g.durable.len() {
            let e = end.min(g.durable.len());
            buf[..e - start].copy_from_slice(&g.durable[start..e]);
        }
        for (woff, data) in &g.pending {
            let (ws, we) = (*woff as usize, *woff as usize + data.len());
            let (a, b) = (ws.max(start), we.min(end));
            if a < b {
                buf[a - start..b - start].copy_from_slice(&data[a - ws..b - ws]);
            }
        }
        Ok(())
    }

    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        // the failing write may still land, in part: it is pending when the power goes
        g.pending.push((off, data.to_vec()));
        g.stats.writes += 1;
        self.power(&mut g)
    }

    fn sync(&self) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        self.power(&mut g)?;
        g.stats.syncs += 1;
        let pending = std::mem::take(&mut g.pending);
        for (off, data) in pending {
            Self::land(&mut g.durable, off, &data);
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let g = self.inner.lock().unwrap();
        if g.down {
            return Err(io::Error::other("simulated power loss"));
        }
        let pending_end = g.pending.iter().map(|(o, d)| *o + d.len() as u64).max().unwrap_or(0);
        Ok((g.durable.len() as u64).max(pending_end))
    }

    /// The cut lands at once, also for the writes not yet synced. When the power goes at this
    /// call, it has landed or it has not (every other call it is one, then the other).
    fn truncate(&self, len: u64) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        let power = self.power(&mut g);
        if power.is_ok() || g.calls % 2 == 0 {
            let len = len as usize;
            if g.durable.len() > len {
                g.durable.truncate(len);
            }
            g.pending.retain_mut(|(off, data)| {
                let off = *off as usize;
                if off >= len {
                    return false;
                }
                data.truncate(len - off);
                true
            });
        }
        power
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_reads_pending_writes_and_crashes_settle_them() {
        let io = SimIo::new();
        io.write_at(0, &[1; 1024]).unwrap();
        io.sync().unwrap();
        io.write_at(512, &[2; 1024]).unwrap();
        let mut buf = [0u8; 2048];
        io.read_at(0, &mut buf).unwrap();
        assert_eq!((buf[0], buf[600], buf[1500], buf[1600]), (1, 2, 2, 0));
        assert_eq!(io.len().unwrap(), 1536);
        io.sync().unwrap();
        let mut seen = SimStats::default();
        for seed in 0..64 {
            io.write_at(512, &[3; 1024]).unwrap();
            let s = io.crash(seed);
            seen.kept += s.kept;
            seen.dropped += s.dropped;
            seen.torn += s.torn;
            io.read_at(0, &mut buf).unwrap();
            assert_eq!(buf[0], 1, "synced data survives");
            // every sector is either the old or the new content, never a mix within a sector
            for s in [512usize, 1024] {
                let v = buf[s];
                assert!(v == 2 || v == 3, "sector {s} holds {v}");
                assert!(buf[s..s + 512].iter().all(|&x| x == v), "sector {s} is torn inside");
            }
            io.write_at(512, &[2; 1024]).unwrap();
            io.sync().unwrap();
        }
        assert!(seen.kept > 0 && seen.dropped > 0 && seen.torn > 0, "{seen:?}");
    }

    #[test]
    fn power_loss_fails_the_scheduled_call_and_everything_after() {
        let io = SimIo::new();
        io.fail_after(2);
        io.write_at(0, &[1; 16]).unwrap();
        assert!(io.write_at(16, &[2; 16]).is_err());
        assert!(io.is_down());
        assert!(io.sync().is_err());
        let mut buf = [9u8; 4];
        assert!(io.read_at(0, &mut buf).is_err());
        io.crash(1);
        assert!(!io.is_down());
        io.sync().unwrap();
    }
}

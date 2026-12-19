//! FUSE filesystem implementation.
//!
//! The mount is inode-based: FUSE node ids are vault entry ids (see
//! [`crate::storage::SqliteBackend`]'s POSIX operations), so renames, hard links and open-but-
//! unlinked files need no path bookkeeping.
//!
//! Threads:
//! - By default one thread serves every request. Each request is a few indexed SQLite
//!   statements on the vault's single write connection, or a memory copy, so the time an
//!   agent waits is dominated by FUSE round trips; handing requests between threads adds a
//!   wake-up to every one of them, and on the benchmarks in `docs/benchmarks` a multi-threaded
//!   session was slower for sequential and parallel workloads alike.
//! - With [`MountConfig::threads`] > 1 the session runs that many request loops (fuser's
//!   multi-threaded session, each loop with its own cloned `/dev/fuse` descriptor), the kernel
//!   may send lookups in one directory in parallel (`FUSE_PARALLEL_DIROPS`), and written files
//!   are saved by a persister thread: `flush`/`release` queue the inode and return at once,
//!   and the persister hashes and stores queued files in batches, inside the mount's group
//!   commit. Until then the spill is the inode's content for every reader and for `stat`.
//! - Either way, stored content is read through a pool of SQLite reader connections (WAL), so
//!   reads never wait for the write connection, and `fsync` saves and commits synchronously.
//!
//! Data path:
//! - **Reads** are ranged: each `read` fetches only the requested range of the content blob with
//!   SQLite incremental blob I/O, and the kernel page cache is kept across opens
//!   (`FOPEN_KEEP_CACHE`) while the content is unchanged.
//! - **Writes** go to a per-inode *spill*, shared by every handle of the inode, so all readers
//!   and writers see one coherent file and its real size. A spill starts in memory and moves to
//!   an unnamed temporary file on local disk once it grows past [`SPILL_MEM_MAX`], so memory
//!   stays bounded whatever the file size. Shared writable `mmap` works through the kernel page
//!   cache, which writes dirty pages back through `write`.
//!
//! Locking: the inode table lock may be held while taking one inode's lock, never the other
//! way round. SQLite connection locks are taken inside the backend's methods and are never
//! held while taking an inode lock.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, BsdFileFlags, Errno, FileAttr, FileHandle, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::error::VfsError;
use crate::fs::FileEntry;
use crate::storage::{hash_reader, AttrChange, NodeKind, SqliteBackend, VaultBackend};

use super::attr::{entry_to_attr, negative_attr, system_time_to_ns, BLOCK_SIZE};
use super::workers::PersistQueue;

/// Maximum file name length.
const NAME_MAX: usize = 255;

/// Spills up to this size stay in memory; larger ones move to a temp file.
pub const SPILL_MEM_MAX: u64 = 128 << 10;

/// With this many files queued for saving, `flush`/`release` save synchronously instead
/// (bounds the memory held by unsaved spills).
const PERSIST_BACKLOG: usize = 512;

/// How long the persister gathers queued files before saving them as one batch.
const PERSIST_GATHER: Duration = Duration::from_millis(2);

/// Tunables for a mount.
#[derive(Debug, Clone)]
pub struct MountConfig {
    /// Mount read-only.
    pub readonly: bool,
    /// How long the kernel may cache attributes.
    pub attr_ttl: Duration,
    /// How long the kernel may cache name lookups.
    pub entry_ttl: Duration,
    /// How long the kernel may cache failed lookups (0 disables negative caching).
    pub negative_ttl: Duration,
    /// Record a file version for every write (off by default: checkpoints are the rollback
    /// mechanism inside a mount, and per-write history keeps every build output alive).
    pub history: bool,
    /// Let the kernel buffer writes (FUSE writeback cache).
    pub writeback_cache: bool,
    /// Where spill files for files being written are created.
    pub spill_dir: PathBuf,
    /// Root of this vault's scratch directories (resolves `avfs-scratch:` symlinks).
    pub scratch_root: Option<PathBuf>,
    /// FUSE request loops (0: `$AVFS_THREADS`, else 1). More than one also saves written
    /// files on a background thread.
    pub threads: usize,
}

/// Symlink target prefix that marks a per-vault scratch directory: a symlink whose target is
/// `avfs-scratch:target` reads back as `<scratch_root>/target`, a real directory on local disk
/// that is not versioned and belongs to the mounted vault only.
pub const SCRATCH_PREFIX: &str = "avfs-scratch:";

impl Default for MountConfig {
    fn default() -> Self {
        Self {
            readonly: false,
            attr_ttl: Duration::from_secs(60),
            entry_ttl: Duration::from_secs(60),
            negative_ttl: Duration::from_secs(30),
            history: false,
            writeback_cache: false,
            spill_dir: std::env::temp_dir(),
            scratch_root: None,
            threads: 0,
        }
    }
}

impl MountConfig {
    /// Request loops to run (`threads`, or `$AVFS_THREADS`, or 1).
    fn worker_threads(&self) -> usize {
        if self.threads > 0 {
            return self.threads;
        }
        std::env::var("AVFS_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1)
    }
}

/// What the kernel may have cached, so that changes made to the vault by another process (a
/// checkpoint restore, `avfs write`) can be invalidated. Shared with the watcher thread.
#[derive(Default)]
pub struct KernelCacheTracker {
    /// Inodes handed to the kernel.
    pub inodes: Mutex<HashSet<u64>>,
    /// Names looked up (positively or negatively).
    pub names: Mutex<HashSet<(u64, OsString)>>,
    /// Bumped by the watcher on every external change.
    pub external_epoch: AtomicU64,
}

/// Where a spill keeps its bytes.
enum SpillData {
    /// Small files: in memory (`len() == size`).
    Mem(Vec<u8>),
    /// Larger files: an unnamed temp file on local disk.
    File(File),
}

/// Unsaved content of a file being written.
struct Spill {
    data: SpillData,
    size: u64,
    dirty: bool,
    /// mtime set explicitly (utimens) since the last write.
    mtime_override: Option<i64>,
    /// Time of the last write or truncate.
    last_write: i64,
}

impl Spill {
    fn mem(data: Vec<u8>) -> Self {
        Self {
            size: data.len() as u64,
            data: SpillData::Mem(data),
            dirty: false,
            mtime_override: None,
            last_write: now_ns(),
        }
    }

    fn file(file: File, size: u64) -> Self {
        Self {
            data: SpillData::File(file),
            size,
            dirty: false,
            mtime_override: None,
            last_write: now_ns(),
        }
    }

    /// Move in-memory content to a temp file in `dir`.
    fn move_to_file(&mut self, dir: &Path) -> std::io::Result<()> {
        if let SpillData::Mem(v) = &self.data {
            let f = tempfile::tempfile_in(dir)?;
            f.write_all_at(v, 0)?;
            self.data = SpillData::File(f);
        }
        Ok(())
    }

    fn write_at(&mut self, dir: &Path, buf: &[u8], offset: u64) -> std::io::Result<()> {
        let end = offset + buf.len() as u64;
        if end > SPILL_MEM_MAX {
            self.move_to_file(dir)?;
        }
        match &mut self.data {
            SpillData::Mem(v) => {
                if (v.len() as u64) < end {
                    v.resize(end as usize, 0);
                }
                v[offset as usize..end as usize].copy_from_slice(buf);
            }
            SpillData::File(f) => f.write_all_at(buf, offset)?,
        }
        self.size = self.size.max(end);
        Ok(())
    }

    fn set_len(&mut self, dir: &Path, len: u64) -> std::io::Result<()> {
        if len > SPILL_MEM_MAX {
            self.move_to_file(dir)?;
        }
        match &mut self.data {
            SpillData::Mem(v) => v.resize(len as usize, 0),
            SpillData::File(f) => f.set_len(len)?,
        }
        self.size = len;
        Ok(())
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let want = buf.len().min((self.size - offset) as usize);
        match &self.data {
            SpillData::Mem(v) => {
                let start = offset as usize;
                buf[..want].copy_from_slice(&v[start..start + want]);
                Ok(want)
            }
            SpillData::File(f) => {
                let mut done = 0;
                while done < want {
                    let n = f.read_at(&mut buf[done..want], offset + done as u64)?;
                    if n == 0 {
                        break;
                    }
                    done += n;
                }
                Ok(done)
            }
        }
    }

    /// Mark as written now.
    fn touch(&mut self) {
        self.dirty = true;
        self.last_write = now_ns();
        self.mtime_override = None;
    }
}

/// State of an inode with open handles (or with written content not saved yet).
struct OpenInode {
    opens: u32,
    /// Stored content (pinned in the backend while open), for reads without a spill.
    hash: Option<[u8; 32]>,
    /// Last known entry, so an open but unlinked file still has attributes.
    entry: FileEntry,
    spill: Option<Spill>,
    /// Large stored content copied out to a temp file as it is read (see [`ReadCache`]).
    rcache: Option<ReadCache>,
    /// In the persister's queue.
    queued: bool,
}

impl OpenInode {
    fn dirty(&self) -> bool {
        self.spill.as_ref().is_some_and(|s| s.dirty)
    }

    /// Nothing holds this inode any more: it can leave the table.
    fn idle(&self) -> bool {
        self.opens == 0 && !self.queued && !self.dirty()
    }
}

type InodeRef = Arc<Mutex<OpenInode>>;

/// Content of a large blob, copied to an unnamed temp file front to back as reads reach it.
/// Reading a big SQLite blob in kernel-sized pieces through a fresh handle each time is
/// quadratic (every open walks the overflow chain from the start); copying forward in large
/// steps through one handle keeps sequential and random reads linear.
struct ReadCache {
    file: std::fs::File,
    filled: u64,
}

/// Blobs larger than this are read through a [`ReadCache`].
const RCACHE_MIN: u64 = 1 << 20;
/// How far past the requested range a [`ReadCache`] is filled at a time.
const RCACHE_STEP: u64 = 8 << 20;

struct Handle {
    ino: u64,
    write: bool,
}

/// Per-operation counts and time, printed at unmount when `AVFS_TRACE` is set.
#[derive(Default)]
pub struct OpTrace {
    enabled: bool,
    ops: Mutex<HashMap<&'static str, (u64, Duration)>>,
}

/// Records one operation's duration when dropped.
pub struct Span<'a> {
    trace: &'a OpTrace,
    op: &'static str,
    start: Option<std::time::Instant>,
}

impl OpTrace {
    fn from_env() -> Self {
        Self {
            enabled: std::env::var_os("AVFS_TRACE").is_some(),
            ops: Mutex::new(HashMap::new()),
        }
    }

    fn span(&self, op: &'static str) -> Span<'_> {
        Span {
            trace: self,
            op,
            start: self.enabled.then(std::time::Instant::now),
        }
    }

    fn report(&self) {
        if !self.enabled {
            return;
        }
        let ops = self.ops.lock().unwrap();
        let mut rows: Vec<_> = ops.iter().collect();
        rows.sort_by_key(|(_, (_, t))| std::cmp::Reverse(*t));
        eprintln!("avfs trace: op count total_ms avg_us");
        for (op, (n, t)) in rows {
            eprintln!(
                "avfs trace: {op} {n} {:.1} {:.1}",
                t.as_secs_f64() * 1e3,
                t.as_secs_f64() * 1e6 / *n as f64
            );
        }
    }
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            let mut ops = self.trace.ops.lock().unwrap();
            let e = ops.entry(self.op).or_default();
            e.0 += 1;
            e.1 += start.elapsed();
        }
    }
}

fn errno(e: &VfsError) -> Errno {
    Errno::from_i32(errno_code(e))
}

fn errno_code(e: &VfsError) -> i32 {
    match e {
        VfsError::NotFound(_) => libc::ENOENT,
        VfsError::AlreadyExists(_) => libc::EEXIST,
        VfsError::NotADirectory(_) => libc::ENOTDIR,
        VfsError::NotAFile(_) => libc::EISDIR,
        VfsError::NotEmpty(_) => libc::ENOTEMPTY,
        VfsError::InvalidPath(_) | VfsError::InvalidInput(_) => libc::EINVAL,
        VfsError::QuotaExceeded(_) => libc::ENOSPC,
        VfsError::PermissionDenied(_) => libc::EPERM,
        VfsError::Unsupported(_) => libc::EOPNOTSUPP,
        VfsError::Io(e) => e.raw_os_error().unwrap_or(libc::EIO),
        _ => libc::EIO,
    }
}

fn time_or_now_ns(t: TimeOrNow) -> i64 {
    match t {
        TimeOrNow::SpecificTime(t) => system_time_to_ns(t),
        TimeOrNow::Now => system_time_to_ns(SystemTime::now()),
    }
}

fn now_ns() -> i64 {
    system_time_to_ns(SystemTime::now())
}

fn ns_to_system_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

macro_rules! tryr {
    ($reply:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                $reply.error(errno(&e));
                return;
            }
        }
    };
}

macro_rules! name_or_reply {
    ($reply:expr, $name:expr) => {{
        if $name.len() > NAME_MAX {
            $reply.error(Errno::from_i32(libc::ENAMETOOLONG));
            return;
        }
        match $name.to_str() {
            Some(n) => n,
            None => {
                $reply.error(Errno::from_i32(libc::EINVAL));
                return;
            }
        }
    }};
}

macro_rules! readonly_check {
    ($self:expr, $reply:expr) => {
        if $self.config.readonly {
            $reply.error(Errno::from_i32(libc::EROFS));
            return;
        }
    };
}

/// The caller of a request, captured before the request is handed to another thread.
#[derive(Clone, Copy)]
struct Caller {
    uid: u32,
    gid: u32,
}

impl Caller {
    fn of(owner: Owner) -> Self {
        Self {
            uid: owner.uid,
            gid: owner.gid,
        }
    }
}

/// Filesystem state shared by the FUSE threads and the persister.
struct Inner {
    backend: Arc<VaultBackend>,
    config: MountConfig,
    uid: u32,
    gid: u32,
    handles: Mutex<HashMap<u64, Handle>>,
    next_fh: AtomicU64,
    inodes: Mutex<HashMap<u64, InodeRef>>,
    dirs: Mutex<HashMap<u64, Arc<Vec<FileEntry>>>>,
    /// Content hash the kernel page cache holds for an inode (decides `FOPEN_KEEP_CACHE`).
    cached_hash: Mutex<HashMap<u64, [u8; 32]>>,
    tracker: Arc<KernelCacheTracker>,
    seen_epoch: AtomicU64,
    trace: OpTrace,
    destroyed: std::sync::atomic::AtomicBool,
    /// Files waiting to be saved; `None` when saving synchronously (one thread).
    persist_queue: Option<PersistQueue>,
}

/// The vault as a FUSE filesystem.
pub struct VfsFilesystem {
    inner: Arc<Inner>,
    persister: Mutex<Option<std::thread::JoinHandle<()>>>,
    threads: usize,
}

impl VfsFilesystem {
    /// Create the filesystem. Mounting requires the SQLite backend.
    pub fn new(
        backend: Arc<VaultBackend>,
        config: MountConfig,
        tracker: Arc<KernelCacheTracker>,
    ) -> Result<Self, VfsError> {
        let Some(db) = backend.as_sqlite() else {
            return Err(VfsError::Unsupported(
                "FUSE mounts require the SQLite backend".to_string(),
            ));
        };
        db.set_private_writes(true);
        // The mount is the vault's only writer while it runs: group metadata writes into
        // transactions that the mount session commits every few milliseconds.
        db.set_batching(true);
        std::fs::create_dir_all(&config.spill_dir)?;
        let seen_epoch = tracker.external_epoch.load(Ordering::Relaxed);
        let threads = config.worker_threads();
        let threaded = threads > 1;
        let inner = Arc::new(Inner {
            backend,
            config,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            inodes: Mutex::new(HashMap::new()),
            dirs: Mutex::new(HashMap::new()),
            cached_hash: Mutex::new(HashMap::new()),
            tracker,
            seen_epoch: AtomicU64::new(seen_epoch),
            trace: OpTrace::from_env(),
            destroyed: std::sync::atomic::AtomicBool::new(false),
            persist_queue: threaded.then(PersistQueue::default),
        });
        let persister = threaded.then(|| {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("avfs-persist".to_string())
                .spawn(move || inner.persister_loop())
                .expect("spawn persister thread")
        });
        Ok(Self {
            inner,
            persister: Mutex::new(persister),
            threads,
        })
    }

    /// Threads that should serve FUSE requests for this filesystem.
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Save every file with unsaved writes and stop the persister (on unmount).
    pub fn persist_all(&self) {
        if let Some(q) = &self.inner.persist_queue {
            q.drain();
        }
        self.inner.persist_all();
    }

    fn stop_persister(&self) {
        if let Some(q) = &self.inner.persist_queue {
            q.stop();
        }
        if let Some(t) = self.persister.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

impl Drop for VfsFilesystem {
    fn drop(&mut self) {
        self.stop_persister();
    }
}

impl Inner {
    fn db(&self) -> &SqliteBackend {
        self.backend
            .as_sqlite()
            .expect("checked in VfsFilesystem::new")
    }

    /// Forget page-cache assumptions after another process changed the vault.
    fn check_external_change(&self) {
        let epoch = self.tracker.external_epoch.load(Ordering::Relaxed);
        if self.seen_epoch.swap(epoch, Ordering::Relaxed) != epoch {
            self.cached_hash.lock().unwrap().clear();
        }
    }

    fn owner(&self, caller: Caller) -> (Option<u32>, Option<u32>) {
        let uid = (caller.uid != self.uid).then_some(caller.uid);
        let gid = (caller.gid != self.gid).then_some(caller.gid);
        (uid, gid)
    }

    fn track_inode(&self, ino: u64) {
        self.tracker.inodes.lock().unwrap().insert(ino);
    }

    fn track_name(&self, parent: u64, name: &OsStr) {
        self.tracker
            .names
            .lock()
            .unwrap()
            .insert((parent, name.to_os_string()));
    }

    fn inode(&self, ino: u64) -> Option<InodeRef> {
        self.inodes.lock().unwrap().get(&ino).cloned()
    }

    /// Current entry for an inode, falling back to the last known one for open files.
    fn entry(&self, ino: u64) -> Result<FileEntry, VfsError> {
        self.entry_live(ino).map(|(e, _)| e)
    }

    /// Like [`entry`](Self::entry), also telling whether the inode still has a name.
    fn entry_live(&self, ino: u64) -> Result<(FileEntry, bool), VfsError> {
        match self.db().entry(ino as i64)? {
            Some(e) => Ok((e, true)),
            None => self
                .inode(ino)
                .map(|st| (st.lock().unwrap().entry.clone(), false))
                .ok_or_else(|| VfsError::NotFound(PathBuf::from(format!("inode {ino}")))),
        }
    }

    /// Attributes of a live entry, reflecting unsaved writes.
    fn attr_of(&self, entry: &FileEntry) -> Result<FileAttr, VfsError> {
        self.attr_of_live(entry, true)
    }

    fn attr_of_live(&self, entry: &FileEntry, live: bool) -> Result<FileAttr, VfsError> {
        let ino = entry.inode() as u64;
        let nlink = if live { self.db().nlink(entry)? } else { 0 };
        let (size, mtime) = match self.inode(ino) {
            Some(r) => {
                let st = r.lock().unwrap();
                match st.spill.as_ref() {
                    Some(spill) => (
                        Some(spill.size),
                        spill.dirty.then(|| {
                            ns_to_system_time(spill.mtime_override.unwrap_or(spill.last_write))
                        }),
                    ),
                    None => (None, None),
                }
            }
            None => (None, None),
        };
        Ok(entry_to_attr(entry, nlink, self.uid, self.gid, size, mtime))
    }

    fn reply_entry(&self, reply: ReplyEntry, entry: &FileEntry) {
        match self.attr_of(entry) {
            Ok(attr) => {
                self.track_inode(attr.ino.0);
                reply.entry(&self.config.entry_ttl, &attr, Generation(0))
            }
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn alloc_fh(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::Relaxed)
    }

    /// Register an open of `entry`, pinning its content. Returns the inode's state.
    fn open_inode(&self, entry: &FileEntry) -> InodeRef {
        let ino = entry.inode() as u64;
        let mut map = self.inodes.lock().unwrap();
        if let Some(r) = map.get(&ino) {
            r.lock().unwrap().opens += 1;
            return r.clone();
        }
        let mut entry = entry.clone();
        if let Some(h) = entry.content_hash {
            let db = self.db();
            db.pin_blob(&h);
            if self.persist_queue.is_some() {
                // Requests run in parallel: the content may have been replaced (and its blob
                // reclaimed) between reading the entry and pinning. Pin what is current now.
                if let Ok(Some(now)) = db.entry(entry.id) {
                    if now.content_hash != Some(h) {
                        if let Some(n) = now.content_hash {
                            db.pin_blob(&n);
                        }
                        let _ = db.unpin_blob(&h);
                        entry = now;
                    }
                }
            }
        }
        let r = Arc::new(Mutex::new(OpenInode {
            opens: 1,
            hash: entry.content_hash,
            entry,
            spill: None,
            rcache: None,
            queued: false,
        }));
        map.insert(ino, r.clone());
        r
    }

    /// Make sure the inode has a spill. With `truncate`, the spill starts empty instead of
    /// holding the current content.
    fn ensure_spill(&self, st: &mut OpenInode, truncate: bool) -> Result<(), VfsError> {
        if let Some(spill) = st.spill.as_mut() {
            if truncate {
                spill.set_len(&self.config.spill_dir, 0)?;
                spill.touch();
            }
            return Ok(());
        }
        let size = st.entry.size;
        let mut spill = match st.hash {
            Some(hash) if !truncate && size > SPILL_MEM_MAX => {
                let file = tempfile::tempfile_in(&self.config.spill_dir)?;
                let copied = self.db().copy_blob_range(&hash, 0, size, &file)?;
                Spill::file(file, copied)
            }
            Some(hash) if !truncate && size > 0 => {
                let mut buf = vec![0u8; size as usize];
                let n = self.db().read_blob_at(&hash, 0, &mut buf)?;
                buf.truncate(n);
                Spill::mem(buf)
            }
            _ => Spill::mem(Vec::new()),
        };
        spill.dirty = truncate;
        st.spill = Some(spill);
        Ok(())
    }

    /// Read from a large stored blob through the inode's [`ReadCache`], extending it as needed.
    fn read_cached(
        &self,
        st: &mut OpenInode,
        hash: [u8; 32],
        total: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, VfsError> {
        let want = (offset + buf.len() as u64).min(total);
        if st.rcache.is_none() {
            st.rcache = Some(ReadCache {
                file: tempfile::tempfile_in(&self.config.spill_dir)?,
                filled: 0,
            });
        }
        let rc = st.rcache.as_mut().unwrap();
        if rc.filled < want {
            let to = want.saturating_add(RCACHE_STEP).min(total);
            let n = self
                .db()
                .copy_blob_range(&hash, rc.filled, to - rc.filled, &rc.file)?;
            rc.filled += n;
        }
        let avail = rc.filled.saturating_sub(offset).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < avail {
            let n = rc
                .file
                .read_at(&mut buf[done..avail], offset + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    /// Save the inode's spill to the vault if it has unsaved writes.
    fn persist_locked(&self, ino: u64, st: &mut OpenInode) -> Result<(), VfsError> {
        let Some(spill) = st.spill.as_mut() else {
            return Ok(());
        };
        if !spill.dirty {
            return Ok(());
        }
        let size = spill.size;
        let mtime = spill.mtime_override.unwrap_or(spill.last_write);
        let db = self.db();
        let hash = match &mut spill.data {
            SpillData::Mem(v) => Sha256::digest(&v[..]).into(),
            SpillData::File(f) => {
                f.seek(SeekFrom::Start(0))?;
                let (h, n) = hash_reader(&mut (&*f).take(size))?;
                if n != size {
                    return Err(VfsError::Internal(format!(
                        "short read while hashing a spill: {n} of {size} bytes"
                    )));
                }
                h
            }
        };
        // Pin before storing: another thread may unlink the last file holding the same content
        // between the store (which finds the blob present) and `set_content`, and its reclaim
        // must not delete the blob in between. The pin then stays as this inode's pin.
        db.pin_blob(&hash);
        let saved = (|| -> Result<(), VfsError> {
            match &mut spill.data {
                SpillData::Mem(v) => {
                    db.store_blob_bytes(v, Some(hash))?;
                }
                SpillData::File(f) => {
                    f.seek(SeekFrom::Start(0))?;
                    db.store_blob(f, size, Some(hash))?;
                }
            }
            match db.set_content(ino as i64, &hash, size, mtime, self.config.history) {
                // Unlinked while open: the content goes away with the last handle.
                Ok(()) | Err(VfsError::NotFound(_)) => Ok(()),
                Err(e) => Err(e),
            }
        })();
        if let Err(e) = saved {
            db.unpin_blob(&hash)?;
            return Err(e);
        }
        spill.dirty = false;
        if let Some(old) = st.hash.replace(hash) {
            db.unpin_blob(&old)?;
        }
        st.entry.size = size;
        st.entry.content_hash = Some(hash);
        // The kernel's page cache already holds exactly what was written.
        self.cached_hash.lock().unwrap().insert(ino, hash);
        Ok(())
    }

    /// Save inode `ino` now, if it has unsaved writes.
    fn persist(&self, ino: u64) -> Result<(), VfsError> {
        match self.inode(ino) {
            Some(r) => self.persist_locked(ino, &mut r.lock().unwrap()),
            None => Ok(()),
        }
    }

    /// Arrange for the inode's unsaved writes to be saved: by the persister, or right away
    /// when saving synchronously or when the persister is far behind.
    fn schedule_persist(&self, ino: u64, st: &mut OpenInode) -> Result<(), VfsError> {
        if !st.dirty() || st.queued {
            return Ok(());
        }
        match &self.persist_queue {
            Some(q) if q.len() < PERSIST_BACKLOG => {
                st.queued = true;
                q.push(ino);
                Ok(())
            }
            _ => self.persist_locked(ino, st),
        }
    }

    /// Persister thread: save queued inodes, a batch at a time, until stopped. Saves join the
    /// mount's group commit, like every other change.
    fn persister_loop(&self) {
        let Some(q) = &self.persist_queue else {
            return;
        };
        while let Some(batch) = q.pop_batch(PERSIST_GATHER) {
            for ino in batch {
                let Some(r) = self.inode(ino) else {
                    continue;
                };
                let _t = self.trace.span("save (persister)");
                let idle = {
                    let mut st = r.lock().unwrap();
                    st.queued = false;
                    if let Err(e) = self.persist_locked(ino, &mut st) {
                        eprintln!("avfs: failed to save inode {ino}: {e}");
                    }
                    st.idle()
                };
                if idle {
                    self.forget_if_idle(ino);
                }
            }
        }
    }

    /// Drop the inode's state (and its content pin) if nothing holds it any more.
    fn forget_if_idle(&self, ino: u64) {
        let released = {
            let mut map = self.inodes.lock().unwrap();
            let idle_hash = match map.get(&ino) {
                Some(r) => {
                    let st = r.lock().unwrap();
                    st.idle().then_some(st.hash)
                }
                None => None,
            };
            if idle_hash.is_some() {
                map.remove(&ino);
            }
            idle_hash
        };
        if let Some(Some(h)) = released {
            if let Err(e) = self.db().unpin_blob(&h) {
                eprintln!("avfs: failed to release inode {ino}: {e}");
            }
        }
    }

    /// Drop one open of `ino`: queue its unsaved writes, and release its state once idle.
    fn close_inode(&self, ino: u64) -> Result<(), VfsError> {
        let Some(r) = self.inode(ino) else {
            return Ok(());
        };
        let (result, idle) = {
            let mut st = r.lock().unwrap();
            st.opens = st.opens.saturating_sub(1);
            let result = self.schedule_persist(ino, &mut st);
            (result, st.idle())
        };
        if idle {
            self.forget_if_idle(ino);
        }
        result
    }

    fn open_flags_for(&self, ino: u64, hash: Option<[u8; 32]>, dirty: bool) -> FopenFlags {
        let mut cached = self.cached_hash.lock().unwrap();
        let keep = match (cached.get(&ino), hash) {
            (Some(c), Some(current)) => !dirty && *c == current,
            _ => false,
        };
        if let Some(h) = hash {
            cached.insert(ino, h);
        }
        if keep {
            FopenFlags::FOPEN_KEEP_CACHE
        } else {
            FopenFlags::empty()
        }
    }

    /// Save every file with unsaved writes.
    fn persist_all(&self) {
        let all: Vec<(u64, InodeRef)> = self
            .inodes
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        for (ino, r) in all {
            let idle = {
                let mut st = r.lock().unwrap();
                st.queued = false;
                if let Err(e) = self.persist_locked(ino, &mut st) {
                    eprintln!("avfs: failed to save inode {ino} on unmount: {e}");
                }
                st.idle()
            };
            if idle {
                self.forget_if_idle(ino);
            }
        }
    }

    // ------------------------------------------------------------------ requests

    fn lookup(&self, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let _t = self.trace.span("lookup");
        self.check_external_change();
        let name_str = name_or_reply!(reply, name);
        match self.db().lookup(parent as i64, name_str) {
            Ok(Some(entry)) => {
                self.track_name(parent, name);
                self.reply_entry(reply, &entry);
            }
            Ok(None) => {
                if self.config.negative_ttl.is_zero() {
                    reply.error(Errno::from_i32(libc::ENOENT));
                } else {
                    self.track_name(parent, name);
                    reply.entry(&self.config.negative_ttl, &negative_attr(), Generation(0));
                }
            }
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn getattr(&self, ino: u64, reply: ReplyAttr) {
        let _t = self.trace.span("getattr");
        self.check_external_change();
        let (entry, live) = tryr!(reply, self.entry_live(ino));
        let attr = tryr!(reply, self.attr_of_live(&entry, live));
        reply.attr(&self.config.attr_ttl, &attr);
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        reply: ReplyAttr,
    ) {
        let _t = self.trace.span("setattr");
        readonly_check!(self, reply);
        let entry = tryr!(reply, self.entry(ino));

        if let Some(new_size) = size {
            if entry.is_dir() {
                reply.error(Errno::from_i32(libc::EISDIR));
                return;
            }
            // Hold an open across the truncate, so the inode's state stays in the table.
            let r = self.open_inode(&entry);
            let result = {
                let mut st = r.lock().unwrap();
                (|| -> Result<(), VfsError> {
                    self.ensure_spill(&mut st, new_size == 0)?;
                    let spill = st.spill.as_mut().unwrap();
                    spill.set_len(&self.config.spill_dir, new_size)?;
                    spill.touch();
                    Ok(())
                })()
            };
            let closed = self.close_inode(ino);
            tryr!(reply, result.and(closed));
        }

        let mtime_ns = mtime.map(time_or_now_ns);
        let change = AttrChange {
            mode: mode.map(|m| m & 0o7777),
            uid: uid.map(|u| (u != self.uid).then_some(u)),
            gid: gid.map(|g| (g != self.gid).then_some(g)),
            atime_ns: atime.map(time_or_now_ns),
            mtime_ns,
        };
        if let Some(t) = mtime_ns {
            // Under the table lock: the persister cannot drop the inode's state meanwhile.
            let map = self.inodes.lock().unwrap();
            if let Some(r) = map.get(&ino) {
                if let Some(spill) = r.lock().unwrap().spill.as_mut() {
                    spill.mtime_override = Some(t);
                }
            }
        }
        let updated = tryr!(reply, self.db().set_attrs(entry.inode(), &change));
        if let Some(r) = self.inode(ino) {
            let mut st = r.lock().unwrap();
            st.entry.mode = updated.mode;
            st.entry.uid = updated.uid;
            st.entry.gid = updated.gid;
        }
        let attr = tryr!(reply, self.attr_of(&updated));
        reply.attr(&self.config.attr_ttl, &attr);
    }

    fn readlink(&self, ino: u64, reply: ReplyData) {
        let _t = self.trace.span("readlink");
        let entry = tryr!(reply, self.entry(ino));
        match entry.link_target {
            Some(t) if entry.is_symlink() => {
                match (t.strip_prefix(SCRATCH_PREFIX), &self.config.scratch_root) {
                    (Some(rel), Some(root)) => {
                        let dir = root.join(rel);
                        tryr!(reply, std::fs::create_dir_all(&dir).map_err(VfsError::from));
                        reply.data(dir.as_os_str().as_bytes());
                    }
                    _ => reply.data(t.as_bytes()),
                }
            }
            _ => reply.error(Errno::from_i32(libc::EINVAL)),
        }
    }

    fn mknod(&self, caller: Caller, parent: u64, name: &OsStr, mode: u32, reply: ReplyEntry) {
        let _t = self.trace.span("mknod");
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        use super::attr::{S_IFIFO, S_IFMT, S_IFREG, S_IFSOCK};
        let kind = match mode & S_IFMT {
            0 | S_IFREG => NodeKind::File,
            // The kernel implements FIFOs and sockets itself; the vault only records the node.
            t @ (S_IFIFO | S_IFSOCK) => NodeKind::Special(t),
            // Device nodes (root only; user FUSE mounts are nodev anyway).
            _ => {
                reply.error(Errno::from_i32(libc::EOPNOTSUPP));
                return;
            }
        };
        let (uid, gid) = self.owner(caller);
        let entry = tryr!(
            reply,
            self.db()
                .create_node(parent as i64, name, kind, mode & 0o7777, uid, gid)
        );
        self.reply_entry(reply, &entry);
    }

    fn mkdir(&self, caller: Caller, parent: u64, name: &OsStr, mode: u32, reply: ReplyEntry) {
        let _t = self.trace.span("mkdir");
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        let (uid, gid) = self.owner(caller);
        let entry = tryr!(
            reply,
            self.db()
                .create_node(parent as i64, name, NodeKind::Dir, mode & 0o7777, uid, gid)
        );
        self.reply_entry(reply, &entry);
    }

    fn remove(&self, parent: u64, name: &OsStr, dir: bool, reply: ReplyEmpty) {
        let _t = self.trace.span(if dir { "rmdir" } else { "unlink" });
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        tryr!(reply, self.db().remove_node(parent as i64, name, dir));
        reply.ok();
    }

    fn symlink(&self, caller: Caller, parent: u64, name: &OsStr, link: &Path, reply: ReplyEntry) {
        let _t = self.trace.span("symlink");
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        let Some(target) = link.to_str() else {
            reply.error(Errno::from_i32(libc::EINVAL));
            return;
        };
        let (uid, gid) = self.owner(caller);
        let entry = tryr!(
            reply,
            self.db().create_node(
                parent as i64,
                name,
                NodeKind::Symlink(target.to_string()),
                0o777,
                uid,
                gid
            )
        );
        self.reply_entry(reply, &entry);
    }

    fn rename(
        &self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let _t = self.trace.span("rename");
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        let newname = name_or_reply!(reply, newname);
        #[cfg(target_os = "linux")]
        let noreplace = {
            if flags & !libc::RENAME_NOREPLACE != 0 {
                // RENAME_EXCHANGE and RENAME_WHITEOUT are not supported.
                reply.error(Errno::from_i32(libc::EINVAL));
                return;
            }
            flags & libc::RENAME_NOREPLACE != 0
        };
        #[cfg(not(target_os = "linux"))]
        let noreplace = {
            let _ = flags;
            false
        };
        tryr!(
            reply,
            self.db()
                .rename_node(parent as i64, name, newparent as i64, newname, noreplace)
        );
        reply.ok();
    }

    fn link(&self, ino: u64, newparent: u64, newname: &OsStr, reply: ReplyEntry) {
        let _t = self.trace.span("link");
        readonly_check!(self, reply);
        let newname = name_or_reply!(reply, newname);
        // Save pending writes first: the new name copies the stored content reference.
        tryr!(reply, self.persist(ino));
        let entry = tryr!(
            reply,
            self.db().link_node(ino as i64, newparent as i64, newname)
        );
        self.reply_entry(reply, &entry);
    }

    fn open(&self, ino: u64, flags: i32, reply: ReplyOpen) {
        let _t = self.trace.span("open");
        self.check_external_change();
        let entry = tryr!(reply, self.entry(ino));
        if entry.is_dir() {
            reply.error(Errno::from_i32(libc::EISDIR));
            return;
        }
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        if write && self.config.readonly {
            reply.error(Errno::from_i32(libc::EROFS));
            return;
        }
        let r = self.open_inode(&entry);
        let (hash, dirty) = {
            let mut st = r.lock().unwrap();
            if write && flags & libc::O_TRUNC != 0 {
                if let Err(e) = self.ensure_spill(&mut st, true) {
                    drop(st);
                    let _ = self.close_inode(ino);
                    reply.error(errno(&e));
                    return;
                }
            }
            (st.hash, st.dirty())
        };
        let fh = self.alloc_fh();
        self.handles
            .lock()
            .unwrap()
            .insert(fh, Handle { ino, write });
        reply.opened(FileHandle(fh), self.open_flags_for(ino, hash, dirty));
    }

    fn create(
        &self,
        caller: Caller,
        parent: u64,
        name: &OsStr,
        mode: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let _t = self.trace.span("create");
        readonly_check!(self, reply);
        let name = name_or_reply!(reply, name);
        let (uid, gid) = self.owner(caller);
        let entry = match self.db().create_node(
            parent as i64,
            name,
            NodeKind::File,
            mode & 0o7777,
            uid,
            gid,
        ) {
            Ok(e) => e,
            Err(VfsError::AlreadyExists(_)) if flags & libc::O_EXCL == 0 => {
                // Raced with another creator: open the existing file instead.
                match self.db().lookup(parent as i64, name) {
                    Ok(Some(e)) if !e.is_dir() => e,
                    _ => {
                        reply.error(Errno::from_i32(libc::EEXIST));
                        return;
                    }
                }
            }
            Err(e) => {
                reply.error(errno(&e));
                return;
            }
        };
        let attr = tryr!(reply, self.attr_of(&entry));
        let ino = attr.ino.0;
        self.open_inode(&entry);
        let fh = self.alloc_fh();
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        self.handles
            .lock()
            .unwrap()
            .insert(fh, Handle { ino, write });
        self.track_inode(ino);
        reply.created(
            &self.config.entry_ttl,
            &attr,
            Generation(0),
            FileHandle(fh),
            FopenFlags::empty(),
        );
    }

    fn read(&self, ino: u64, offset: u64, size: u32, reply: ReplyData) {
        let _t = self.trace.span("read");
        if let Some(r) = self.inode(ino) {
            let mut st = r.lock().unwrap();
            if let Some(spill) = &st.spill {
                if offset >= spill.size {
                    reply.data(&[]);
                    return;
                }
                let len = (size as u64).min(spill.size - offset) as usize;
                let mut buf = vec![0u8; len];
                let n = tryr!(
                    reply,
                    spill.read_at(&mut buf, offset).map_err(VfsError::from)
                );
                reply.data(&buf[..n]);
                return;
            }
            let Some(hash) = st.hash else {
                reply.data(&[]);
                return;
            };
            let total = st.entry.size;
            if offset >= total {
                reply.data(&[]);
                return;
            }
            let len = (size as u64).min(total - offset) as usize;
            let mut buf = vec![0u8; len];
            if total > RCACHE_MIN {
                let n = tryr!(
                    reply,
                    self.read_cached(&mut st, hash, total, offset, &mut buf)
                );
                reply.data(&buf[..n]);
                return;
            }
            // Small stored content: read it without holding the inode.
            drop(st);
            let n = tryr!(reply, self.db().read_blob_at(&hash, offset, &mut buf));
            reply.data(&buf[..n]);
            return;
        }
        // Not open (should not happen): read the stored content.
        let entry = tryr!(reply, self.entry(ino));
        let Some(hash) = entry.content_hash else {
            reply.data(&[]);
            return;
        };
        let len = (size as u64).min(entry.size.saturating_sub(offset)) as usize;
        let mut buf = vec![0u8; len];
        let n = tryr!(reply, self.db().read_blob_at(&hash, offset, &mut buf));
        reply.data(&buf[..n]);
    }

    fn write(&self, ino: u64, fh: u64, offset: u64, data: &[u8], reply: ReplyWrite) {
        let _t = self.trace.span("write");
        readonly_check!(self, reply);
        let handle_ok = match self.handles.lock().unwrap().get(&fh) {
            Some(h) => h.write || self.config.writeback_cache,
            // Writeback of mmap'ed pages may arrive on any handle; require an open inode.
            None => true,
        };
        let Some(r) = self.inode(ino).filter(|_| handle_ok) else {
            reply.error(Errno::from_i32(libc::EBADF));
            return;
        };
        let mut st = r.lock().unwrap();
        tryr!(reply, self.ensure_spill(&mut st, false));
        let spill = st.spill.as_mut().unwrap();
        tryr!(
            reply,
            spill
                .write_at(&self.config.spill_dir, data, offset)
                .map_err(VfsError::from)
        );
        spill.touch();
        reply.written(data.len() as u32);
    }

    fn flush(&self, ino: u64, reply: ReplyEmpty) {
        let _t = self.trace.span("flush");
        if let Some(r) = self.inode(ino) {
            let mut st = r.lock().unwrap();
            tryr!(reply, self.schedule_persist(ino, &mut st));
        }
        reply.ok();
    }

    fn release(&self, fh: u64, reply: ReplyEmpty) {
        let _t = self.trace.span("release");
        let Some(handle) = self.handles.lock().unwrap().remove(&fh) else {
            reply.ok();
            return;
        };
        tryr!(reply, self.close_inode(handle.ino));
        reply.ok();
    }

    fn fsync(&self, ino: u64, reply: ReplyEmpty) {
        let _t = self.trace.span("fsync");
        tryr!(reply, self.persist(ino));
        tryr!(reply, self.db().commit_batch());
        reply.ok();
    }

    fn opendir(&self, ino: u64, reply: ReplyOpen) {
        let _t = self.trace.span("opendir");
        self.check_external_change();
        let entry = tryr!(reply, self.entry(ino));
        if !entry.is_dir() {
            reply.error(Errno::from_i32(libc::ENOTDIR));
            return;
        }
        let children = tryr!(reply, self.db().list_children(ino as i64));
        let fh = self.alloc_fh();
        self.dirs.lock().unwrap().insert(fh, Arc::new(children));
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    fn listing(&self, fh: u64) -> Option<Arc<Vec<FileEntry>>> {
        self.dirs.lock().unwrap().get(&fh).cloned()
    }

    fn readdir(&self, ino: u64, fh: u64, offset: u64, mut reply: ReplyDirectory) {
        let _t = self.trace.span("readdir");
        let Some(children) = self.listing(fh) else {
            reply.error(Errno::from_i32(libc::EBADF));
            return;
        };
        let parent = tryr!(reply, self.entry(ino))
            .parent_id
            .unwrap_or(ino as i64) as u64;
        let mut i = offset as usize;
        loop {
            let (child_ino, kind, name): (u64, fuser::FileType, &OsStr) = match i {
                0 => (ino, fuser::FileType::Directory, OsStr::new(".")),
                1 => (parent, fuser::FileType::Directory, OsStr::new("..")),
                n => match children.get(n - 2) {
                    Some(c) => (
                        c.inode() as u64,
                        match c.file_type {
                            crate::fs::FileType::Directory => fuser::FileType::Directory,
                            crate::fs::FileType::Symlink => fuser::FileType::Symlink,
                            crate::fs::FileType::Special => super::attr::special_kind(c.mode),
                            crate::fs::FileType::File => fuser::FileType::RegularFile,
                        },
                        OsStr::from_bytes(c.name.as_bytes()),
                    ),
                    None => break,
                },
            };
            if reply.add(INodeNo(child_ino), (i + 1) as u64, kind, name) {
                break;
            }
            i += 1;
        }
        reply.ok();
    }

    fn readdirplus(&self, ino: u64, fh: u64, offset: u64, mut reply: ReplyDirectoryPlus) {
        let _t = self.trace.span("readdirplus");
        let Some(children) = self.listing(fh) else {
            reply.error(Errno::from_i32(libc::EBADF));
            return;
        };
        let dir = tryr!(reply, self.entry(ino));
        let parent = match dir.parent_id {
            Some(p) => tryr!(reply, self.entry(p as u64)),
            None => dir.clone(),
        };
        let mut i = offset as usize;
        loop {
            // The listing was taken at opendir; attributes must be current, or the kernel
            // would cache a size from before writes that finished since (rustc reads a dir
            // while other rustc processes write object files into it).
            let fresh;
            let (entry, name): (&FileEntry, &OsStr) = match i {
                0 => (&dir, OsStr::new(".")),
                1 => (&parent, OsStr::new("..")),
                n => match children.get(n - 2) {
                    Some(c) => match tryr!(reply, self.db().entry(c.id)) {
                        Some(e) if e.name == c.name && e.parent_id == c.parent_id => {
                            fresh = e;
                            (&fresh, OsStr::from_bytes(c.name.as_bytes()))
                        }
                        // Removed or renamed since opendir: leave it out.
                        _ => {
                            i += 1;
                            continue;
                        }
                    },
                    None => break,
                },
            };
            let attr = tryr!(reply, self.attr_of(entry));
            if i >= 2 {
                self.track_inode(attr.ino.0);
                self.track_name(ino, name);
            }
            if reply.add(
                attr.ino,
                (i + 1) as u64,
                name,
                &self.config.entry_ttl,
                &attr,
                Generation(0),
            ) {
                break;
            }
            i += 1;
        }
        reply.ok();
    }

    fn releasedir(&self, fh: u64, reply: ReplyEmpty) {
        let _t = self.trace.span("releasedir");
        self.dirs.lock().unwrap().remove(&fh);
        reply.ok();
    }

    fn fsyncdir(&self, reply: ReplyEmpty) {
        let _t = self.trace.span("fsyncdir");
        tryr!(reply, self.db().commit_batch());
        reply.ok();
    }

    fn statfs(&self, reply: ReplyStatfs) {
        let _t = self.trace.span("statfs");
        // Report the free space of the disk the vault lives on: tools check it before writing.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let dir = std::ffi::CString::new(self.config.spill_dir.as_os_str().as_bytes())
            .unwrap_or_default();
        let rc = unsafe { libc::statvfs(dir.as_ptr(), &mut st) };
        if rc == 0 {
            let scale = (st.f_frsize as u64).max(1) / BLOCK_SIZE as u64;
            let scale = scale.max(1);
            reply.statfs(
                st.f_blocks as u64 * scale,
                st.f_bfree as u64 * scale,
                st.f_bavail as u64 * scale,
                st.f_files as u64,
                st.f_ffree as u64,
                BLOCK_SIZE,
                NAME_MAX as u32,
                BLOCK_SIZE,
            );
        } else {
            reply.statfs(
                1 << 24,
                1 << 23,
                1 << 23,
                1 << 20,
                1 << 19,
                BLOCK_SIZE,
                255,
                BLOCK_SIZE,
            );
        }
    }

    fn access(&self, ino: u64, reply: ReplyEmpty) {
        let _t = self.trace.span("access");
        // The kernel checks permissions itself (`default_permissions`); only existence here.
        tryr!(reply, self.entry(ino));
        reply.ok();
    }

    fn fallocate(&self, ino: u64, offset: u64, length: u64, mode: i32, reply: ReplyEmpty) {
        let _t = self.trace.span("fallocate");
        readonly_check!(self, reply);
        if mode != 0 {
            reply.error(Errno::from_i32(libc::EOPNOTSUPP));
            return;
        }
        let Some(r) = self.inode(ino) else {
            reply.error(Errno::from_i32(libc::EBADF));
            return;
        };
        let mut st = r.lock().unwrap();
        tryr!(reply, self.ensure_spill(&mut st, false));
        let spill = st.spill.as_mut().unwrap();
        let end = offset.saturating_add(length);
        if end > spill.size {
            tryr!(
                reply,
                spill
                    .set_len(&self.config.spill_dir, end)
                    .map_err(VfsError::from)
            );
            spill.dirty = true;
            spill.last_write = now_ns();
        }
        reply.ok();
    }
}

impl Filesystem for VfsFilesystem {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        #[cfg_attr(target_os = "macos", allow(unused_mut))]
        let mut wanted = InitFlags::FUSE_ATOMIC_O_TRUNC
            | InitFlags::FUSE_BIG_WRITES
            | InitFlags::FUSE_ASYNC_READ;
        // macFUSE does not define these.
        #[cfg(not(target_os = "macos"))]
        {
            wanted |= InitFlags::FUSE_DO_READDIRPLUS
                | InitFlags::FUSE_READDIRPLUS_AUTO
                | InitFlags::FUSE_CACHE_SYMLINKS;
            if self.threads > 1 {
                // Requests are served concurrently: let the kernel send lookups and readdirs
                // in one directory in parallel.
                wanted |= InitFlags::FUSE_PARALLEL_DIROPS;
            }
            if self.inner.config.writeback_cache {
                wanted |= InitFlags::FUSE_WRITEBACK_CACHE;
            }
        }
        // Ask only for what the kernel offers: an old kernel may lack some.
        let _ = config.add_capabilities(wanted & config.capabilities());
        let _ = config.set_max_write(1 << 20);
        let _ = config
            .set_max_readahead(1 << 20)
            .or_else(|max| config.set_max_readahead(max));
        let _ = config.set_max_background(64);
        let _ = config.set_congestion_threshold(48);
        Ok(())
    }

    fn destroy(&self) {
        if self.inner.destroyed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.trace.report();
        self.persist_all();
        self.stop_persister();
        let db = self.inner.db();
        db.set_batching(false);
        let _ = db.compact_light();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.inner.lookup(parent.0, name, reply);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.inner.getattr(ino.0, reply);
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        self.inner
            .setattr(ino.0, mode, uid, gid, size, atime, mtime, reply);
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        self.inner.readlink(ino.0, reply);
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        self.inner
            .mknod(Caller::of(owner), parent.0, name, mode, reply);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        self.inner
            .mkdir(Caller::of(owner), parent.0, name, mode, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.inner.remove(parent.0, name, false, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.inner.remove(parent.0, name, true, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        self.inner
            .symlink(Caller::of(owner), parent.0, link_name, target, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        self.inner
            .rename(parent.0, name, newparent.0, newname, flags.bits(), reply);
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        self.inner.link(ino.0, newparent.0, newname, reply);
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        self.inner.open(ino.0, flags.0, reply);
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        self.inner
            .create(Caller::of(owner), parent.0, name, mode, flags, reply);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.inner.read(ino.0, offset, size, reply);
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.inner.write(ino.0, fh.0, offset, data, reply);
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.inner.flush(ino.0, reply);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.inner.release(fh.0, reply);
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.inner.fsync(ino.0, reply);
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.inner.opendir(ino.0, reply);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        self.inner.readdir(ino.0, fh.0, offset, reply);
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        reply: ReplyDirectoryPlus,
    ) {
        self.inner.readdirplus(ino.0, fh.0, offset, reply);
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.inner.releasedir(fh.0, reply);
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.inner.fsyncdir(reply);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        self.inner.statfs(reply);
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        self.inner.access(ino.0, reply);
    }

    fn fallocate(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        self.inner.fallocate(ino.0, offset, length, mode, reply);
    }
}

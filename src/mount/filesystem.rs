//! FUSE filesystem implementation.
//!
//! The mount is inode-based: FUSE node ids are vault entry ids (see
//! [`crate::storage::SqliteBackend`]'s POSIX operations), so renames, hard links and open-but-
//! unlinked files need no path bookkeeping.
//!
//! Data path:
//! - **Reads** are ranged: each `read` fetches only the requested range of the content blob with
//!   SQLite incremental blob I/O, and the kernel page cache is kept across opens
//!   (`FOPEN_KEEP_CACHE`) while the content is unchanged.
//! - **Writes** go to a per-inode *spill file*: an unnamed temporary file on local disk, created
//!   on the first write (filled with the current content) and shared by every handle of the
//!   inode, so all readers and writers see one coherent file and its real size. On
//!   `flush`/`fsync`/last `release` the spill is hashed and stored as a blob, streaming in fixed
//!   chunks, so memory stays bounded whatever the file size. Shared writable `mmap` works through
//!   the kernel page cache, which writes dirty pages back through `write`.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    consts, FileAttr, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow,
};

use crate::error::VfsError;
use crate::fs::FileEntry;
use crate::storage::{AttrChange, NodeKind, SqliteBackend, VaultBackend};

use super::attr::{entry_to_attr, negative_attr, system_time_to_ns, BLOCK_SIZE};

/// Maximum file name length.
const NAME_MAX: usize = 255;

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
        }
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

/// Unsaved content of a file being written.
struct Spill {
    file: File,
    size: u64,
    dirty: bool,
    /// mtime set explicitly (utimens) since the last write.
    mtime_override: Option<i64>,
    /// Time of the last write or truncate.
    last_write: i64,
}

/// State of an inode with open handles.
struct OpenInode {
    opens: u32,
    /// Stored content (pinned in the backend while open), for reads without a spill.
    hash: Option<[u8; 32]>,
    /// Last known entry, so an open but unlinked file still has attributes.
    entry: FileEntry,
    spill: Option<Spill>,
    /// Large stored content copied out to a temp file as it is read (see [`ReadCache`]).
    rcache: Option<ReadCache>,
}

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

/// The vault as a FUSE filesystem.
pub struct VfsFilesystem {
    backend: Arc<VaultBackend>,
    config: MountConfig,
    uid: u32,
    gid: u32,
    handles: HashMap<u64, Handle>,
    inodes: HashMap<u64, OpenInode>,
    dirs: HashMap<u64, Vec<FileEntry>>,
    next_fh: u64,
    /// Content hash the kernel page cache holds for an inode (decides `FOPEN_KEEP_CACHE`).
    cached_hash: HashMap<u64, [u8; 32]>,
    tracker: Arc<KernelCacheTracker>,
    seen_epoch: u64,
    trace: Arc<OpTrace>,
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

fn errno(e: &VfsError) -> i32 {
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
            $reply.error(libc::ENAMETOOLONG);
            return;
        }
        match $name.to_str() {
            Some(n) => n,
            None => {
                $reply.error(libc::EINVAL);
                return;
            }
        }
    }};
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
        Ok(Self {
            backend,
            config,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            handles: HashMap::new(),
            inodes: HashMap::new(),
            dirs: HashMap::new(),
            next_fh: 1,
            cached_hash: HashMap::new(),
            tracker,
            seen_epoch,
            trace: Arc::new(OpTrace::from_env()),
        })
    }

    fn db(&self) -> &SqliteBackend {
        self.backend
            .as_sqlite()
            .expect("checked in VfsFilesystem::new")
    }

    /// Forget page-cache assumptions after another process changed the vault.
    fn check_external_change(&mut self) {
        let epoch = self.tracker.external_epoch.load(Ordering::Relaxed);
        if epoch != self.seen_epoch {
            self.seen_epoch = epoch;
            self.cached_hash.clear();
        }
    }

    fn owner(&self, req: &Request) -> (Option<u32>, Option<u32>) {
        let uid = (req.uid() != self.uid).then_some(req.uid());
        let gid = (req.gid() != self.gid).then_some(req.gid());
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

    /// Current entry for an inode, falling back to the last known one for open files.
    fn entry(&self, ino: u64) -> Result<FileEntry, VfsError> {
        self.entry_live(ino).map(|(e, _)| e)
    }

    /// Like [`entry`](Self::entry), also telling whether the inode still has a name.
    fn entry_live(&self, ino: u64) -> Result<(FileEntry, bool), VfsError> {
        match self.db().entry(ino as i64)? {
            Some(e) => Ok((e, true)),
            None => self
                .inodes
                .get(&ino)
                .map(|st| (st.entry.clone(), false))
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
        let (size, mtime) = match self.inodes.get(&ino).and_then(|st| st.spill.as_ref()) {
            Some(spill) => (
                Some(spill.size),
                spill
                    .dirty
                    .then(|| ns_to_system_time(spill.mtime_override.unwrap_or(spill.last_write))),
            ),
            None => (None, None),
        };
        Ok(entry_to_attr(entry, nlink, self.uid, self.gid, size, mtime))
    }

    fn reply_entry(&self, reply: ReplyEntry, entry: &FileEntry) {
        match self.attr_of(entry) {
            Ok(attr) => {
                self.track_inode(attr.ino);
                reply.entry(&self.config.entry_ttl, &attr, 0)
            }
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn alloc_fh(&mut self) -> u64 {
        let fh = self.next_fh;
        self.next_fh += 1;
        fh
    }

    /// Register an open of `entry`, pinning its content.
    fn open_inode(&mut self, entry: &FileEntry) {
        let ino = entry.inode() as u64;
        if let Some(st) = self.inodes.get_mut(&ino) {
            st.opens += 1;
            return;
        }
        if let Some(h) = &entry.content_hash {
            self.db().pin_blob(h);
        }
        self.inodes.insert(
            ino,
            OpenInode {
                opens: 1,
                hash: entry.content_hash,
                entry: entry.clone(),
                spill: None,
                rcache: None,
            },
        );
    }

    /// Make sure inode `ino` (which must be open) has a spill file. With `truncate`, the spill
    /// starts empty instead of holding the current content.
    fn ensure_spill(&mut self, ino: u64, truncate: bool) -> Result<(), VfsError> {
        let spill_dir = self.config.spill_dir.clone();
        let (hash, size) = {
            let st = self
                .inodes
                .get(&ino)
                .ok_or_else(|| VfsError::Internal(format!("inode {ino} not open")))?;
            if st.spill.is_some() {
                if truncate {
                    let st = self.inodes.get_mut(&ino).unwrap();
                    let spill = st.spill.as_mut().unwrap();
                    spill.file.set_len(0)?;
                    spill.size = 0;
                    spill.dirty = true;
                    spill.last_write = now_ns();
                    spill.mtime_override = None;
                }
                return Ok(());
            }
            (st.hash, st.entry.size)
        };
        let file = tempfile::tempfile_in(&spill_dir)?;
        let mut copied = 0u64;
        if !truncate {
            if let Some(hash) = hash {
                copied = self.db().copy_blob_range(&hash, 0, size, &file)?;
            }
        }
        let st = self.inodes.get_mut(&ino).unwrap();
        st.spill = Some(Spill {
            file,
            size: copied,
            dirty: truncate,
            mtime_override: None,
            last_write: now_ns(),
        });
        Ok(())
    }

    /// Read from a large stored blob through the inode's [`ReadCache`], extending it as needed.
    fn read_cached(
        &mut self,
        ino: u64,
        hash: [u8; 32],
        total: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, VfsError> {
        let spill_dir = self.config.spill_dir.clone();
        let want = (offset + buf.len() as u64).min(total);
        let (needs_fill, filled) = {
            let st = self.inodes.get_mut(&ino).unwrap();
            if st.rcache.is_none() {
                st.rcache = Some(ReadCache {
                    file: tempfile::tempfile_in(&spill_dir)?,
                    filled: 0,
                });
            }
            let rc = st.rcache.as_ref().unwrap();
            (rc.filled < want, rc.filled)
        };
        if needs_fill {
            let to = want.saturating_add(RCACHE_STEP).min(total);
            let st = self.inodes.get(&ino).unwrap();
            let rc = st.rcache.as_ref().unwrap();
            let n = self
                .db()
                .copy_blob_range(&hash, filled, to - filled, &rc.file)?;
            let st = self.inodes.get_mut(&ino).unwrap();
            st.rcache.as_mut().unwrap().filled = filled + n;
        }
        let rc = self.inodes[&ino].rcache.as_ref().unwrap();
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

    /// Save inode `ino`'s spill to the vault if it has unsaved writes.
    fn persist(&mut self, ino: u64) -> Result<(), VfsError> {
        let history = self.config.history;
        let Some(st) = self.inodes.get_mut(&ino) else {
            return Ok(());
        };
        let Some(spill) = st.spill.as_mut() else {
            return Ok(());
        };
        if !spill.dirty {
            return Ok(());
        }
        let size = spill.size;
        let mtime = spill.mtime_override.unwrap_or(spill.last_write);
        spill.file.seek(SeekFrom::Start(0))?;
        let db = self.backend.as_sqlite().expect("checked in new");
        let hash = db.store_blob(&mut spill.file, size, None)?;
        match db.set_content(ino as i64, &hash, size, mtime, history) {
            Ok(()) => {}
            // Unlinked while open: the content goes away with the last handle.
            Err(VfsError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        spill.dirty = false;
        db.pin_blob(&hash);
        if let Some(old) = st.hash.replace(hash) {
            db.unpin_blob(&old)?;
        }
        st.entry.size = size;
        st.entry.content_hash = Some(hash);
        // The kernel's page cache already holds exactly what was written.
        self.cached_hash.insert(ino, hash);
        Ok(())
    }

    /// Drop one open of `ino`, saving and releasing its state on the last one.
    fn close_inode(&mut self, ino: u64) -> Result<(), VfsError> {
        let result = self.persist(ino);
        let last = match self.inodes.get_mut(&ino) {
            Some(st) => {
                st.opens = st.opens.saturating_sub(1);
                st.opens == 0
            }
            None => false,
        };
        if last {
            if let Some(st) = self.inodes.remove(&ino) {
                if let Some(h) = st.hash {
                    self.db().unpin_blob(&h)?;
                }
            }
        }
        result
    }

    fn open_flags_for(&self, ino: u64, hash: Option<[u8; 32]>) -> u32 {
        match (self.cached_hash.get(&ino), hash) {
            (Some(cached), Some(current)) if *cached == current => consts::FOPEN_KEEP_CACHE,
            _ => 0,
        }
    }

    /// Save every file with unsaved writes (on unmount).
    pub fn persist_all(&mut self) {
        let inos: Vec<u64> = self.inodes.keys().copied().collect();
        for ino in inos {
            if let Err(e) = self.persist(ino) {
                eprintln!("avfs: failed to save inode {ino} on unmount: {e}");
            }
        }
    }
}

impl Filesystem for VfsFilesystem {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        let mut wanted = consts::FUSE_DO_READDIRPLUS
            | consts::FUSE_READDIRPLUS_AUTO
            | consts::FUSE_ATOMIC_O_TRUNC
            | consts::FUSE_CACHE_SYMLINKS
            | consts::FUSE_BIG_WRITES;
        if self.config.writeback_cache {
            wanted |= consts::FUSE_WRITEBACK_CACHE;
        }
        // Ask for each capability separately: an old kernel may lack some.
        for bit in 0..32 {
            let cap = wanted & (1 << bit);
            if cap != 0 {
                let _ = config.add_capabilities(cap);
            }
        }
        let _ = config.set_max_write(1 << 20);
        let _ = config
            .set_max_readahead(1 << 20)
            .or_else(|max| config.set_max_readahead(max));
        let _ = config.set_max_background(64);
        Ok(())
    }

    fn destroy(&mut self) {
        self.trace.report();
        self.persist_all();
        self.db().set_batching(false);
        let _ = self.db().compact_light();
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let trace = self.trace.clone();
        let _t = trace.span("lookup");
        self.check_external_change();
        let name_str = name_or_reply!(reply, name);
        match self.db().lookup(parent as i64, name_str) {
            Ok(Some(entry)) => {
                self.track_name(parent, name);
                self.reply_entry(reply, &entry);
            }
            Ok(None) => {
                if self.config.negative_ttl.is_zero() {
                    reply.error(libc::ENOENT);
                } else {
                    self.track_name(parent, name);
                    reply.entry(&self.config.negative_ttl, &negative_attr(), 0);
                }
            }
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, reply: ReplyAttr) {
        let trace = self.trace.clone();
        let _t = trace.span("getattr");
        self.check_external_change();
        let (entry, live) = tryr!(reply, self.entry_live(ino));
        let attr = tryr!(reply, self.attr_of_live(&entry, live));
        reply.attr(&self.config.attr_ttl, &attr);
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &mut self,
        _req: &Request,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("setattr");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let entry = tryr!(reply, self.entry(ino));

        if let Some(new_size) = size {
            if entry.is_dir() {
                reply.error(libc::EISDIR);
                return;
            }
            let temporary = !self.inodes.contains_key(&ino);
            if temporary {
                self.open_inode(&entry);
            }
            let result = (|| -> Result<(), VfsError> {
                self.ensure_spill(ino, new_size == 0)?;
                let spill = self.inodes.get_mut(&ino).unwrap().spill.as_mut().unwrap();
                spill.file.set_len(new_size)?;
                spill.size = new_size;
                spill.dirty = true;
                spill.last_write = now_ns();
                spill.mtime_override = None;
                Ok(())
            })();
            let closed = if temporary {
                self.close_inode(ino)
            } else {
                Ok(())
            };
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
            if let Some(spill) = self.inodes.get_mut(&ino).and_then(|st| st.spill.as_mut()) {
                spill.mtime_override = Some(t);
            }
        }
        let updated = tryr!(reply, self.db().set_attrs(entry.inode(), &change));
        if let Some(st) = self.inodes.get_mut(&ino) {
            st.entry.mode = updated.mode;
            st.entry.uid = updated.uid;
            st.entry.gid = updated.gid;
        }
        let attr = tryr!(reply, self.attr_of(&updated));
        reply.attr(&self.config.attr_ttl, &attr);
    }

    fn readlink(&mut self, _req: &Request, ino: u64, reply: ReplyData) {
        let trace = self.trace.clone();
        let _t = trace.span("readlink");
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
            _ => reply.error(libc::EINVAL),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mknod(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("mknod");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        let kind = match mode & libc::S_IFMT {
            0 | libc::S_IFREG => NodeKind::File,
            // The kernel implements FIFOs and sockets itself; the vault only records the node.
            t @ (libc::S_IFIFO | libc::S_IFSOCK) => NodeKind::Special(t),
            // Device nodes (root only; user FUSE mounts are nodev anyway).
            _ => {
                reply.error(libc::EOPNOTSUPP);
                return;
            }
        };
        let (uid, gid) = self.owner(req);
        let entry = tryr!(
            reply,
            self.db()
                .create_node(parent as i64, name, kind, mode & 0o7777, uid, gid)
        );
        self.reply_entry(reply, &entry);
    }

    fn mkdir(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("mkdir");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        let (uid, gid) = self.owner(req);
        let entry = tryr!(
            reply,
            self.db()
                .create_node(parent as i64, name, NodeKind::Dir, mode & 0o7777, uid, gid)
        );
        self.reply_entry(reply, &entry);
    }

    fn unlink(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("unlink");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        tryr!(reply, self.db().remove_node(parent as i64, name, false));
        reply.ok();
    }

    fn rmdir(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("rmdir");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        tryr!(reply, self.db().remove_node(parent as i64, name, true));
        reply.ok();
    }

    fn symlink(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        link: &std::path::Path,
        reply: ReplyEntry,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("symlink");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        let Some(target) = link.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let (uid, gid) = self.owner(req);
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
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("rename");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        let newname = name_or_reply!(reply, newname);
        #[cfg(target_os = "linux")]
        let noreplace = {
            if flags & !libc::RENAME_NOREPLACE != 0 {
                // RENAME_EXCHANGE and RENAME_WHITEOUT are not supported.
                reply.error(libc::EINVAL);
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

    fn link(
        &mut self,
        _req: &Request,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("link");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let newname = name_or_reply!(reply, newname);
        // Save pending writes first: the new name copies the stored content reference.
        tryr!(reply, self.persist(ino));
        let entry = tryr!(
            reply,
            self.db().link_node(ino as i64, newparent as i64, newname)
        );
        self.reply_entry(reply, &entry);
    }

    fn open(&mut self, _req: &Request, ino: u64, flags: i32, reply: ReplyOpen) {
        let trace = self.trace.clone();
        let _t = trace.span("open");
        self.check_external_change();
        let entry = tryr!(reply, self.entry(ino));
        if entry.is_dir() {
            reply.error(libc::EISDIR);
            return;
        }
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        if write && self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        self.open_inode(&entry);
        if write && flags & libc::O_TRUNC != 0 {
            if let Err(e) = self.ensure_spill(ino, true) {
                let _ = self.close_inode(ino);
                reply.error(errno(&e));
                return;
            }
        }
        let fh = self.alloc_fh();
        self.handles.insert(fh, Handle { ino, write });
        let hash = self.inodes.get(&ino).and_then(|st| st.hash);
        let open_flags = self.open_flags_for(ino, hash);
        if let Some(h) = hash {
            self.cached_hash.insert(ino, h);
        }
        reply.opened(fh, open_flags);
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("create");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        let name = name_or_reply!(reply, name);
        let (uid, gid) = self.owner(req);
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
                        reply.error(libc::EEXIST);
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
        let ino = attr.ino;
        self.open_inode(&entry);
        let fh = self.alloc_fh();
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        self.handles.insert(fh, Handle { ino, write });
        self.track_inode(ino);
        reply.created(&self.config.entry_ttl, &attr, 0, fh, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("read");
        let offset = offset.max(0) as u64;
        if let Some(st) = self.inodes.get(&ino) {
            if let Some(spill) = &st.spill {
                if offset >= spill.size {
                    reply.data(&[]);
                    return;
                }
                let len = (size as u64).min(spill.size - offset) as usize;
                let mut buf = vec![0u8; len];
                let n = tryr!(
                    reply,
                    spill.file.read_at(&mut buf, offset).map_err(VfsError::from)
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
                let n = tryr!(reply, self.read_cached(ino, hash, total, offset, &mut buf));
                reply.data(&buf[..n]);
                return;
            }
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

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        _req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("write");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        match self.handles.get(&fh) {
            Some(h) if h.write || self.config.writeback_cache => {}
            Some(_) => {
                reply.error(libc::EBADF);
                return;
            }
            None => {
                // Writeback of mmap'ed pages may arrive on any handle; require an open inode.
                if !self.inodes.contains_key(&ino) {
                    reply.error(libc::EBADF);
                    return;
                }
            }
        }
        tryr!(reply, self.ensure_spill(ino, false));
        let spill = self.inodes.get_mut(&ino).unwrap().spill.as_mut().unwrap();
        let offset = offset.max(0) as u64;
        tryr!(
            reply,
            spill
                .file
                .write_all_at(data, offset)
                .map_err(VfsError::from)
        );
        spill.size = spill.size.max(offset + data.len() as u64);
        spill.dirty = true;
        spill.last_write = now_ns();
        spill.mtime_override = None;
        reply.written(data.len() as u32);
    }

    fn flush(&mut self, _req: &Request, ino: u64, _fh: u64, _lock_owner: u64, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("flush");
        tryr!(reply, self.persist(ino));
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("release");
        let Some(handle) = self.handles.remove(&fh) else {
            reply.ok();
            return;
        };
        tryr!(reply, self.close_inode(handle.ino));
        reply.ok();
    }

    fn fsync(&mut self, _req: &Request, ino: u64, _fh: u64, _datasync: bool, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("fsync");
        tryr!(reply, self.persist(ino));
        tryr!(reply, self.db().commit_batch());
        reply.ok();
    }

    fn opendir(&mut self, _req: &Request, ino: u64, _flags: i32, reply: ReplyOpen) {
        let trace = self.trace.clone();
        let _t = trace.span("opendir");
        self.check_external_change();
        let entry = tryr!(reply, self.entry(ino));
        if !entry.is_dir() {
            reply.error(libc::ENOTDIR);
            return;
        }
        let children = tryr!(reply, self.db().list_children(ino as i64));
        let fh = self.alloc_fh();
        self.dirs.insert(fh, children);
        reply.opened(fh, 0);
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("readdir");
        let Some(children) = self.dirs.get(&fh) else {
            reply.error(libc::EBADF);
            return;
        };
        let parent = tryr!(reply, self.entry(ino))
            .parent_id
            .unwrap_or(ino as i64) as u64;
        let mut i = offset.max(0) as usize;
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
            if reply.add(child_ino, (i + 1) as i64, kind, name) {
                break;
            }
            i += 1;
        }
        reply.ok();
    }

    fn readdirplus(
        &mut self,
        _req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("readdirplus");
        let Some(children) = self.dirs.get(&fh).cloned() else {
            reply.error(libc::EBADF);
            return;
        };
        let dir = tryr!(reply, self.entry(ino));
        let parent = match dir.parent_id {
            Some(p) => tryr!(reply, self.entry(p as u64)),
            None => dir.clone(),
        };
        let mut i = offset.max(0) as usize;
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
                self.track_inode(attr.ino);
                self.track_name(ino, name);
            }
            if reply.add(
                attr.ino,
                (i + 1) as i64,
                name,
                &self.config.entry_ttl,
                &attr,
                0,
            ) {
                break;
            }
            i += 1;
        }
        reply.ok();
    }

    fn releasedir(&mut self, _req: &Request, _ino: u64, fh: u64, _flags: i32, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("releasedir");
        self.dirs.remove(&fh);
        reply.ok();
    }

    fn fsyncdir(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("fsyncdir");
        tryr!(reply, self.db().commit_batch());
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request, _ino: u64, reply: ReplyStatfs) {
        let trace = self.trace.clone();
        let _t = trace.span("statfs");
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

    fn access(&mut self, _req: &Request, ino: u64, _mask: i32, reply: ReplyEmpty) {
        let trace = self.trace.clone();
        let _t = trace.span("access");
        // The kernel checks permissions itself (`default_permissions`); only existence here.
        tryr!(reply, self.entry(ino));
        reply.ok();
    }

    fn fallocate(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        length: i64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let trace = self.trace.clone();
        let _t = trace.span("fallocate");
        if self.config.readonly {
            reply.error(libc::EROFS);
            return;
        }
        if mode != 0 {
            reply.error(libc::EOPNOTSUPP);
            return;
        }
        if !self.inodes.contains_key(&ino) {
            reply.error(libc::EBADF);
            return;
        }
        tryr!(reply, self.ensure_spill(ino, false));
        let spill = self.inodes.get_mut(&ino).unwrap().spill.as_mut().unwrap();
        let end = (offset.max(0) + length.max(0)) as u64;
        if end > spill.size {
            tryr!(reply, spill.file.set_len(end).map_err(VfsError::from));
            spill.size = end;
            spill.dirty = true;
            spill.last_write = now_ns();
        }
        reply.ok();
    }
}

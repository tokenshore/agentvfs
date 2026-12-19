//! Library-level mount sessions.
//!
//! A mount runs the FUSE session loop plus a small watcher thread. The watcher notices when
//! another process changes the vault (a checkpoint restore, `avfs write`) through SQLite's
//! `data_version` and tells the kernel to drop what it cached for this mount, so long attribute
//! and entry cache timeouts stay safe.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fuser::{BackgroundSession, Config, INodeNo, MountOption, Notifier, Session, SessionACL};

use crate::error::{Result, VfsError};
use crate::mount::{KernelCacheTracker, MountConfig, VfsFilesystem};
use crate::storage::VaultBackend;

/// Lifecycle state of a mount session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountState {
    Unmounted,
    Mounting,
    Mounted,
    Unmounting,
}

impl MountState {
    pub fn is_mounted(&self) -> bool {
        matches!(self, MountState::Mounted)
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, MountState::Unmounted | MountState::Unmounting)
    }
}

/// A mount running in a background thread of this process.
pub struct MountSession {
    mountpoint: PathBuf,
    session: Option<BackgroundSession>,
    watcher: Option<Watcher>,
    owned_mountpoint: bool,
    state: MountState,
}

impl MountSession {
    /// Mount in a background thread with default tunables.
    pub fn spawn(
        workspace_name: &str,
        backend: Arc<VaultBackend>,
        mountpoint: PathBuf,
        readonly: bool,
        allow_other: bool,
        create_mountpoint: bool,
    ) -> Result<Self> {
        let config = MountConfig {
            readonly,
            spill_dir: default_spill_dir(),
            scratch_root: crate::vault::Config::default_base_dir()
                .ok()
                .map(|b| b.join("scratch").join(workspace_name)),
            ..MountConfig::default()
        };
        Self::spawn_with(
            workspace_name,
            backend,
            mountpoint,
            config,
            allow_other,
            create_mountpoint,
        )
    }

    /// Mount in a background thread.
    pub fn spawn_with(
        workspace_name: &str,
        backend: Arc<VaultBackend>,
        mountpoint: PathBuf,
        config: MountConfig,
        allow_other: bool,
        create_mountpoint: bool,
    ) -> Result<Self> {
        prepare_mountpoint(&mountpoint, create_mountpoint)?;
        let tracker = Arc::new(KernelCacheTracker::default());
        let readonly = config.readonly;
        let vfs = VfsFilesystem::new(backend.clone(), config, tracker.clone())?;
        let options = mount_options(workspace_name, readonly, allow_other, vfs.threads());
        let session = Session::new(vfs, &mountpoint, &options)
            .map_err(|e| VfsError::Internal(format!("mount failed: {}", e)))?;
        let watcher = Watcher::start(backend, tracker, session.notifier());
        let session = session
            .spawn()
            .map_err(|e| VfsError::Internal(format!("mount failed: {}", e)))?;

        Ok(Self {
            mountpoint,
            session: Some(session),
            watcher: Some(watcher),
            owned_mountpoint: create_mountpoint,
            state: MountState::Mounted,
        })
    }

    /// Mount and serve requests on this thread until the filesystem is unmounted (by
    /// `fusermount -u`, `avfs unmount`, or SIGINT/SIGTERM/SIGHUP, which unmount it). Pending
    /// writes are saved before returning. `on_ready` runs once the mount is live.
    pub fn mount_foreground(
        workspace_name: &str,
        backend: Arc<VaultBackend>,
        mountpoint: &Path,
        config: MountConfig,
        allow_other: bool,
        on_ready: impl FnOnce(),
    ) -> Result<()> {
        prepare_mountpoint(mountpoint, false)?;
        // Block the termination signals before any thread starts, so only the signal thread
        // below receives them.
        #[cfg(unix)]
        let sigset = block_termination_signals();

        let tracker = Arc::new(KernelCacheTracker::default());
        let readonly = config.readonly;
        let vfs = VfsFilesystem::new(backend.clone(), config, tracker.clone())?;
        let options = mount_options(workspace_name, readonly, allow_other, vfs.threads());
        let mut session = Session::new(vfs, mountpoint, &options)
            .map_err(|e| VfsError::Internal(format!("mount failed: {}", e)))?;
        let watcher = Watcher::start(backend, tracker, session.notifier());

        #[cfg(unix)]
        {
            let mut unmounter = session.unmount_callable();
            let mp = mountpoint.to_path_buf();
            std::thread::spawn(move || {
                let mut sig: libc::c_int = 0;
                // SAFETY: sigset was initialised by block_termination_signals.
                unsafe { libc::sigwait(&sigset, &mut sig) };
                // Dropping the mount runs fusermount -u; fall back to a lazy unmount if files
                // are still open, so the session loop ends either way.
                let _ = unmounter.unmount();
                if crate::mount::util::is_mountpoint(&mp) {
                    let _ = crate::mount::util::unmount_path(&mp, true);
                }
            });
        }

        on_ready();
        let result = session
            .run()
            .map_err(|e| VfsError::Internal(format!("fuse session failed: {}", e)));
        // run() has called destroy(), which saved pending writes.
        watcher.stop();
        result
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub fn state(&self) -> MountState {
        self.state
    }

    /// Explicitly unmount the session, returning an error if unmount fails.
    /// Safe to call multiple times; subsequent calls are no-ops.
    pub fn unmount(&mut self) -> Result<()> {
        if self.state.is_terminal() {
            return Ok(());
        }

        self.state = MountState::Unmounting;

        if let Some(watcher) = self.watcher.take() {
            watcher.stop();
        }
        if let Some(session) = self.session.take() {
            // Unmounts, then waits for the session thread, which saves pending writes.
            if let Err(e) = session.umount_and_join() {
                eprintln!("avfs: unmount of {} failed: {e}", self.mountpoint.display());
            }
        }

        if self.owned_mountpoint {
            if let Err(e) = fs::remove_dir(&self.mountpoint) {
                // Only report error if directory still exists
                if self.mountpoint.exists() {
                    return Err(VfsError::Io(e));
                }
            }
        }

        self.state = MountState::Unmounted;
        Ok(())
    }
}

impl Drop for MountSession {
    fn drop(&mut self) {
        if let Err(e) = self.unmount() {
            eprintln!("avfs: mount session cleanup failed: {}", e);
        }
    }
}

/// How long a mount's batched metadata writes may stay uncommitted. `fsync` commits at once.
/// Longer intervals rewrite hot index pages less often (the same directory and index pages are
/// written to the WAL once per commit), which is most of the cost of a burst of file creates.
const COMMIT_INTERVAL: Duration = Duration::from_millis(20);

/// WAL auto-checkpoint threshold of a mounted vault's main connection, in pages.
const MOUNT_AUTOCHECKPOINT_PAGES: i64 = 32768;

/// How often the vault is polled for changes made by other processes.
const EXTERNAL_POLL: Duration = Duration::from_millis(250);

/// How often the WAL is checkpointed into the vault file, from a separate connection.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);

/// Commits the mount's batched writes, and polls the vault for changes made by other processes
/// to invalidate kernel caches.
struct Watcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn start(
        backend: Arc<VaultBackend>,
        tracker: Arc<KernelCacheTracker>,
        notifier: Notifier,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let Some(db) = backend.as_sqlite() else {
                return;
            };
            // Checkpoints run here, on their own connection, not inside a commit on the
            // connection every request needs; the high threshold is only a safety net.
            if let Err(e) = db.set_wal_autocheckpoint(MOUNT_AUTOCHECKPOINT_PAGES) {
                eprintln!("avfs: {e}");
            }
            let mut last = db.data_version().ok();
            let mut last_poll = Instant::now();
            let mut last_checkpoint = Instant::now();
            while !stop_flag.load(Ordering::Relaxed) {
                // Commit the mount's batched writes shortly after they happen.
                std::thread::sleep(COMMIT_INTERVAL);
                if let Err(e) = db.commit_batch() {
                    eprintln!("avfs: commit failed: {e}");
                }
                if last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
                    last_checkpoint = Instant::now();
                    if let Err(e) = db.checkpoint_passive() {
                        eprintln!("avfs: checkpoint failed: {e}");
                    }
                }
                if last_poll.elapsed() < EXTERNAL_POLL {
                    continue;
                }
                last_poll = Instant::now();
                let now = db.data_version().ok();
                if now == last {
                    continue;
                }
                last = now;
                tracker.external_epoch.fetch_add(1, Ordering::Relaxed);
                let names: Vec<_> = tracker.names.lock().unwrap().drain().collect();
                for (parent, name) in names {
                    let _ = notifier.inval_entry(INodeNo(parent), &name);
                }
                let inodes: Vec<_> = tracker.inodes.lock().unwrap().iter().copied().collect();
                for ino in inodes {
                    let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(unix)]
fn block_termination_signals() -> libc::sigset_t {
    // SAFETY: plain libc signal-mask calls on a zeroed, initialised sigset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// Where spill files go by default: `$AVFS_SPILL_DIR`, else `spill/` in the avfs home
/// (`$AVFS_HOME` or `~/.avfs`: local disk, not a RAM-backed `/tmp`).
pub fn default_spill_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AVFS_SPILL_DIR") {
        return PathBuf::from(dir);
    }
    crate::vault::Config::default_base_dir()
        .map(|b| b.join("spill"))
        .unwrap_or_else(|_| std::env::temp_dir())
}

/// Session configuration: mount options, and `threads` request loops, each with its own
/// cloned `/dev/fuse` descriptor so the kernel hands requests to them in parallel.
fn mount_options(
    workspace_name: &str,
    readonly: bool,
    allow_other: bool,
    threads: usize,
) -> Config {
    let mut options = vec![
        MountOption::FSName(crate::vault::mounts::mount_source(
            &crate::vault::Config::default_base_dir().unwrap_or_default(),
            workspace_name,
        )),
        MountOption::Subtype("avfs".to_string()),
        // The kernel enforces file modes and ownership.
        MountOption::DefaultPermissions,
        // atime is not tracked on reads.
        MountOption::NoAtime,
    ];

    if readonly {
        options.push(MountOption::RO);
    }

    let mut config = Config::default();
    config.mount_options = options;
    config.acl = if allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    config.n_threads = Some(threads.max(1));
    config.clone_fd = cfg!(target_os = "linux") && threads > 1;
    config
}

fn prepare_mountpoint(mountpoint: &Path, create: bool) -> Result<()> {
    if mountpoint.exists() {
        if !mountpoint.is_dir() {
            return Err(VfsError::NotADirectory(mountpoint.to_path_buf()));
        }
        return Ok(());
    }

    if !create {
        return Err(VfsError::NotFound(mountpoint.to_path_buf()));
    }

    fs::create_dir_all(mountpoint)?;
    Ok(())
}

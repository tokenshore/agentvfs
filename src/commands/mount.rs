//! mount command - mount a vault as a FUSE filesystem.
//!
//! Without `--foreground` the command starts a background daemon (a detached copy of itself
//! running with `--foreground`), waits until the mount is live, records a pidfile and returns.
//! The daemon exits on its own once the filesystem is unmounted, whether by `avfs unmount`,
//! `fusermount3 -u`, or a SIGTERM to the daemon (which unmounts first).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use clap::Args;
use serde::{Deserialize, Serialize};

use crate::commands::Output;
use crate::error::{Result, VfsError};
use crate::mount::{MountConfig, SCRATCH_PREFIX};
use crate::runtime::mount_session::MountSession;
use crate::runtime::workspace::WorkspaceService;
use crate::storage::{NodeKind, SqliteBackend};
use crate::vault::{Config, VaultManager};

#[derive(Args)]
pub struct MountArgs {
    /// Name of the vault to mount
    pub vault: String,

    /// Mount point (directory)
    pub mountpoint: String,

    /// Run in the foreground instead of starting a background daemon
    #[arg(short, long)]
    pub foreground: bool,

    /// Mount read-only. A vault that is already mounted can be mounted again read-only.
    #[arg(short, long, visible_alias = "read-only")]
    pub readonly: bool,

    /// Allow a second writable mount of a vault that is already mounted. Unsafe: each mount
    /// caches the vault's metadata in its own memory, so two writers can overwrite or hide
    /// each other's changes. Prefer `--read-only` or a fork (`avfs vault fork`).
    #[arg(long)]
    pub allow_shared: bool,

    /// Allow other users to access the mount
    #[arg(long)]
    pub allow_other: bool,

    /// Write the daemon's pid here (default: $AVFS_HOME/run/MOUNTPOINT.json, $AVFS_HOME defaults to ~/.avfs)
    #[arg(long)]
    pub pidfile: Option<PathBuf>,

    /// Keep a version of every file on every save (off by default; use checkpoints)
    #[arg(long)]
    pub history: bool,

    /// Let the kernel buffer writes (FUSE writeback cache): faster many-small-writes workloads,
    /// at the cost of a crash losing more unsaved data
    #[arg(long)]
    pub writeback_cache: bool,

    /// Seconds the kernel may cache attributes and names (changes from other processes are
    /// still invalidated promptly)
    #[arg(long, default_value_t = 60.0)]
    pub cache_ttl: f64,

    /// Seconds the kernel may cache failed lookups (0 disables negative caching)
    #[arg(long, default_value_t = 30.0)]
    pub negative_ttl: f64,

    /// Path (relative to the vault root) to serve from a per-vault scratch directory on local
    /// disk instead of the versioned store, e.g. `target` or `node_modules/.cache`. Repeatable.
    /// Scratch content is isolated per vault, never checkpointed, and deleted with the vault.
    #[arg(long = "scratch", value_name = "PATH")]
    pub scratch: Vec<String>,

    /// With `--scratch`: if the vault holds a real directory at the scratch path (a warm
    /// `target/` imported into the base vault, say), copy it into the scratch directory when
    /// that is empty, then replace it in the vault with the scratch link. Without this flag
    /// such a directory is an error.
    #[arg(long, requires = "scratch")]
    pub scratch_seed: bool,

    /// FUSE request loops serving the mount (default 1, or $AVFS_THREADS). More threads let
    /// parallel readers overlap, but add a thread hand-off to every request
    #[arg(long, default_value_t = 0)]
    pub threads: usize,

    /// Internal: this process is the background daemon
    #[arg(long, hide = true)]
    pub daemon_child: bool,
}

#[derive(Serialize)]
struct MountOutput {
    vault: String,
    mountpoint: String,
    readonly: bool,
    pid: u32,
}

/// What a mount's pidfile records.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MountRecord {
    pub pid: u32,
    pub vault: String,
    pub mountpoint: PathBuf,
}

/// Default pidfile path for a mount point.
pub fn default_pidfile(config: &Config, mountpoint: &Path) -> PathBuf {
    crate::vault::mounts::pidfile_path(config.base_dir(), mountpoint)
}

/// Per-vault scratch root.
pub fn scratch_root(config: &Config, vault: &str) -> PathBuf {
    config.base_dir().join("scratch").join(vault)
}

pub fn run(args: MountArgs, output: &Output) -> Result<()> {
    let mountpoint = Path::new(&args.mountpoint);
    if !mountpoint.exists() {
        return Err(VfsError::NotFound(mountpoint.to_path_buf()));
    }
    if !mountpoint.is_dir() {
        return Err(VfsError::NotADirectory(mountpoint.to_path_buf()));
    }
    let mountpoint = mountpoint.canonicalize()?;
    let config = Config::new()?;
    let pidfile = args
        .pidfile
        .clone()
        .unwrap_or_else(|| default_pidfile(&config, &mountpoint));

    check_not_mounted(&config, &args, &mountpoint)?;

    if !args.foreground && !args.daemon_child {
        return spawn_daemon(&args, &mountpoint, &pidfile, output);
    }

    let manager = VaultManager::new()?;
    let _ = manager.open(&args.vault)?;
    let backend = WorkspaceService::new()?.open(&args.vault)?;
    let Some(db) = backend.as_sqlite() else {
        return Err(VfsError::Unsupported(
            "FUSE mounts require the SQLite backend".to_string(),
        ));
    };
    ensure_scratch_links(
        db,
        &args.scratch,
        args.scratch_seed
            .then(|| scratch_root(&config, &args.vault)),
    )?;

    let mount_config = MountConfig {
        readonly: args.readonly,
        attr_ttl: Duration::from_secs_f64(args.cache_ttl.max(0.0)),
        entry_ttl: Duration::from_secs_f64(args.cache_ttl.max(0.0)),
        negative_ttl: Duration::from_secs_f64(args.negative_ttl.max(0.0)),
        history: args.history,
        writeback_cache: args.writeback_cache,
        spill_dir: config.base_dir().join("spill"),
        scratch_root: Some(scratch_root(&config, &args.vault)),
        threads: args.threads,
    };

    let record = MountRecord {
        pid: std::process::id(),
        vault: args.vault.clone(),
        mountpoint: mountpoint.clone(),
    };
    let daemon = args.daemon_child;
    let json = output.is_json();
    let vault = args.vault.clone();
    let mp_display = mountpoint.display().to_string();
    let pidfile_for_ready = pidfile.clone();
    // Set once this process has written the pidfile: a mount that fails must not delete the
    // pidfile of another, live mount of the same mount point.
    let wrote_pidfile = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wrote = wrote_pidfile.clone();

    let result = MountSession::mount_foreground(
        &args.vault,
        backend.clone(),
        &mountpoint,
        mount_config,
        args.allow_other,
        move || {
            if let Some(parent) = pidfile_for_ready.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(s) = serde_json::to_string(&record) {
                if std::fs::write(&pidfile_for_ready, s).is_ok() {
                    wrote.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            if daemon {
                // Tell the parent we are live, then detach from its pipe.
                let mut out = std::io::stdout();
                let _ = writeln!(out, "ready {}", std::process::id());
                let _ = out.flush();
                redirect_stdout_to_null();
            } else if !json {
                println!("Mounted {vault} at {mp_display} (foreground; Ctrl+C to unmount)");
            }
        },
    );
    if wrote_pidfile.load(std::sync::atomic::Ordering::SeqCst) {
        remove_own_pidfile(&pidfile);
    }
    result
}

/// Remove `pidfile` if it still records this process.
fn remove_own_pidfile(pidfile: &Path) {
    let ours = std::fs::read_to_string(pidfile)
        .ok()
        .and_then(|s| serde_json::from_str::<MountRecord>(&s).ok())
        .is_some_and(|r| r.pid == std::process::id());
    if ours {
        let _ = std::fs::remove_file(pidfile);
    }
}

/// Refuse to mount over an avfs mount, and to mount a vault that is already mounted unless
/// the new mount is read-only or `--allow-shared` is given.
fn check_not_mounted(config: &Config, args: &MountArgs, mountpoint: &Path) -> Result<()> {
    use crate::vault::mounts;

    let record: Option<MountRecord> = std::fs::read_to_string(default_pidfile(config, mountpoint))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|r: &MountRecord| crate::commands::unmount::process_alive(r.pid));
    let table = mounts::avfs_mount_table()
        .into_iter()
        .find(|(mp, _)| mp == mountpoint);
    // Linux has a mount table to ask; elsewhere a running daemon's pidfile is the evidence.
    let mounted = if cfg!(target_os = "linux") {
        table.is_some()
    } else {
        record.is_some()
    };
    if mounted {
        let vault = record
            .as_ref()
            .map(|r| r.vault.clone())
            .or_else(|| {
                table
                    .as_ref()
                    .and_then(|(_, src)| mounts::vault_of_source(config.base_dir(), src))
            })
            .unwrap_or_else(|| "unknown".to_string());
        let pid = record
            .as_ref()
            .map(|r| format!("pid {}", r.pid))
            .unwrap_or_else(|| "daemon pid unknown".to_string());
        let stale = table.is_some() && crate::commands::status::probe(mountpoint).is_err();
        return Err(VfsError::InvalidInput(if stale {
            format!(
                "{} has a stale avfs mount (vault {vault}); clean it up with 'avfs unmount \
                 --lazy {}' first",
                mountpoint.display(),
                mountpoint.display()
            )
        } else {
            format!(
                "{} is already mounted (vault {vault}, {pid}); use 'avfs unmount {}' first",
                mountpoint.display(),
                mountpoint.display()
            )
        }));
    }

    if args.readonly || args.allow_shared {
        return Ok(());
    }
    if let Some(m) = mounts::vault_mounts(config.base_dir(), &args.vault)
        .into_iter()
        .next()
    {
        let pid = m.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
        return Err(VfsError::InvalidInput(format!(
            "vault '{}' is already mounted at {}{pid}; unmount it first, mount it again with \
             --read-only, or fork it (avfs vault fork) for a second writer. --allow-shared \
             permits a second writable mount, which is unsafe: the mounts do not see each \
             other's cached metadata",
            args.vault,
            m.mountpoint.display()
        )));
    }
    Ok(())
}

/// Start `avfs mount --daemon-child` detached, wait until it reports the mount is live.
fn spawn_daemon(
    args: &MountArgs,
    mountpoint: &Path,
    pidfile: &Path,
    output: &Output,
) -> Result<()> {
    let exe = std::env::current_exe()?;
    let config = Config::new()?;
    let log_dir = config.base_dir().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("mount-{}.log", args.vault));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;

    let mut cmd = Command::new(exe);
    cmd.arg("mount")
        .arg(&args.vault)
        .arg(mountpoint)
        .arg("--daemon-child")
        .arg("--pidfile")
        .arg(pidfile)
        .arg("--cache-ttl")
        .arg(args.cache_ttl.to_string())
        .arg("--negative-ttl")
        .arg(args.negative_ttl.to_string());
    if args.readonly {
        cmd.arg("--readonly");
    }
    if args.allow_shared {
        cmd.arg("--allow-shared");
    }
    if args.allow_other {
        cmd.arg("--allow-other");
    }
    if args.history {
        cmd.arg("--history");
    }
    if args.writeback_cache {
        cmd.arg("--writeback-cache");
    }
    for s in &args.scratch {
        cmd.arg("--scratch").arg(s);
    }
    if args.scratch_seed {
        cmd.arg("--scratch-seed");
    }
    if args.threads > 0 {
        cmd.arg("--threads").arg(args.threads.to_string());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; detaches the daemon from our terminal.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut line = String::new();
    let _ = BufReader::new(stdout).read_line(&mut line);
    if !line.starts_with("ready") {
        let status = child.wait()?;
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(VfsError::Internal(format!(
            "mount daemon failed ({status}): {}",
            tail.join("; ")
        )));
    }
    let pid = child.id();
    if output.is_json() {
        output.print_json(&MountOutput {
            vault: args.vault.clone(),
            mountpoint: mountpoint.display().to_string(),
            readonly: args.readonly,
            pid,
        });
    } else {
        println!(
            "Mounted {} at {} (pid {pid}); unmount with 'avfs unmount {}'",
            args.vault,
            mountpoint.display(),
            mountpoint.display()
        );
    }
    Ok(())
}

fn redirect_stdout_to_null() {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
            // SAFETY: dup2 onto stdout with a valid descriptor.
            unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
        }
    }
}

/// Make each `--scratch` path a scratch symlink in the vault (creating it if missing). With
/// `seed_root` (`--scratch-seed`), a real directory at the path is first copied into the scratch
/// directory under `seed_root` (if that is empty) and then removed from the vault.
fn ensure_scratch_links(
    db: &SqliteBackend,
    paths: &[String],
    seed_root: Option<PathBuf>,
) -> Result<()> {
    for raw in paths {
        let rel = raw.trim_matches('/');
        if rel.is_empty()
            || rel
                .split('/')
                .any(|c| c == ".." || c == "." || c.is_empty())
        {
            return Err(VfsError::InvalidInput(format!("bad --scratch path: {raw}")));
        }
        let target = format!("{SCRATCH_PREFIX}{rel}");
        let mut parent = 1i64;
        let comps: Vec<&str> = rel.split('/').collect();
        for dir in &comps[..comps.len() - 1] {
            parent = match db.lookup(parent, dir)? {
                Some(e) if e.is_dir() => e.id,
                Some(_) => {
                    return Err(VfsError::NotADirectory(PathBuf::from(dir.to_string())));
                }
                None => {
                    db.create_node(parent, dir, NodeKind::Dir, 0o755, None, None)?
                        .id
                }
            };
        }
        let name = comps[comps.len() - 1];
        match db.lookup(parent, name)? {
            Some(e) if e.is_symlink() && e.link_target.as_deref() == Some(target.as_str()) => {}
            Some(e) if e.is_symlink() => {
                db.remove_node(parent, name, false)?;
                db.create_node(parent, name, NodeKind::Symlink(target), 0o777, None, None)?;
            }
            Some(e) => {
                let Some(root) = &seed_root else {
                    return Err(VfsError::AlreadyExists(PathBuf::from(format!(
                        "/{rel} exists in the vault; pass --scratch-seed to move it to the \
                         scratch directory, or remove it (avfs rm -r) first"
                    ))));
                };
                let dest = root.join(rel);
                let empty = std::fs::read_dir(&dest)
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(true);
                if empty {
                    std::fs::create_dir_all(&dest)?;
                    seed_scratch(db, &e, &dest)?;
                }
                db.remove_tree(parent, name)?;
                db.create_node(parent, name, NodeKind::Symlink(target), 0o777, None, None)?;
            }
            None => {
                db.create_node(parent, name, NodeKind::Symlink(target), 0o777, None, None)?;
            }
        }
        exclude_from_git(db, rel)?;
    }
    Ok(())
}

/// Copy the vault entry `entry` to `dest` on local disk, keeping modes, symlinks and
/// nanosecond mtimes (cargo and other build tools compare them), so a seeded build directory
/// stays warm. A directory's contents go into `dest` itself.
fn seed_scratch(db: &SqliteBackend, entry: &crate::fs::FileEntry, dest: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mtime = mount_mtime(entry);
    match entry.file_type {
        crate::fs::FileType::Directory => {
            std::fs::create_dir_all(dest)?;
            for child in db.list_children(entry.id)? {
                seed_scratch(db, &child, &dest.join(&child.name))?;
            }
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(entry.perm()))?;
            set_mtime(dest, mtime)?;
        }
        crate::fs::FileType::Symlink => {
            if let Some(t) = &entry.link_target {
                std::os::unix::fs::symlink(t, dest)?;
            }
        }
        crate::fs::FileType::File => {
            let f = std::fs::File::create(dest)?;
            if let Some(hash) = &entry.content_hash {
                db.copy_blob_range(hash, 0, entry.size, &f)?;
            }
            f.set_permissions(std::fs::Permissions::from_mode(entry.perm()))?;
            f.set_modified(mtime)?;
        }
        // FIFOs and sockets have no content worth seeding.
        crate::fs::FileType::Special => {}
    }
    Ok(())
}

fn mount_mtime(entry: &crate::fs::FileEntry) -> std::time::SystemTime {
    let ns = entry.modified_at.timestamp_nanos_opt().unwrap_or(0);
    if ns >= 0 {
        std::time::UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        std::time::UNIX_EPOCH
    }
}

fn set_mtime(path: &Path, t: std::time::SystemTime) -> Result<()> {
    let f = std::fs::File::open(path)?;
    f.set_times(std::fs::FileTimes::new().set_modified(t))?;
    Ok(())
}

/// Add `/<rel>` to the vault's `.git/info/exclude`, if the vault holds a git checkout, so the
/// scratch symlink does not show up as untracked (a `target/` pattern only matches directories).
fn exclude_from_git(db: &SqliteBackend, rel: &str) -> Result<()> {
    let Some(git) = db.lookup(1, ".git")? else {
        return Ok(());
    };
    if !git.is_dir() {
        return Ok(());
    }
    let info = match db.lookup(git.id, "info")? {
        Some(e) if e.is_dir() => e,
        Some(_) => return Ok(()),
        None => db.create_node(git.id, "info", NodeKind::Dir, 0o755, None, None)?,
    };
    let file = match db.lookup(info.id, "exclude")? {
        Some(e) if e.is_file() => e,
        Some(_) => return Ok(()),
        None => db.create_node(info.id, "exclude", NodeKind::File, 0o644, None, None)?,
    };
    let mut content = vec![0u8; file.size as usize];
    if let Some(hash) = &file.content_hash {
        let n = db.read_blob_at(hash, 0, &mut content)?;
        content.truncate(n);
    }
    let line = format!("/{rel}");
    let text = String::from_utf8_lossy(&content);
    if text.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    if !content.is_empty() && !content.ends_with(b"\n") {
        content.push(b'\n');
    }
    content.extend_from_slice(format!("# avfs scratch (outside the vault)\n{line}\n").as_bytes());
    let size = content.len() as u64;
    let hash = db.store_blob(&mut std::io::Cursor::new(content), size, None)?;
    db.set_content(file.inode(), &hash, size, crate::storage::now_ns(), false)?;
    Ok(())
}

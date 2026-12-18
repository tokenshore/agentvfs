//! Inode-oriented POSIX operations on the SQLite backend.
//!
//! The FUSE mount works on inode numbers rather than paths: lookups go through the
//! `(parent_id, name)` index, and every namespace change runs in a single transaction that also
//! maintains the `paths` table used by the CLI.
//!
//! Inode numbers are row ids. Ids are never reused (`AUTOINCREMENT`), so a recycled id can
//! never alias an inode the kernel still holds.
//!
//! Hard links: every name of a hard-linked file is its own row in `files`, and all of them carry
//! the same `ino`, which is the id of the *primary* row. Content, mode, owner and times are inode
//! attributes, so updates apply to the whole group (`WHERE id = g OR ino = g`). The primary row
//! is never deleted while other names exist: unlinking the primary's name moves the primary row
//! into another name's place instead, so the inode number stays an id that exists.
//!
//! Private blobs: in shared-blob vaults, content written through a mount goes into this vault's
//! own `local_blobs` table (single-file vaults always use `contents`). Forks therefore never
//! contend on the shared store while agents work, and a fork's new content is reclaimed as soon
//! as nothing references it, or when the fork is deleted.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use rusqlite::{params, Connection, OptionalExtension};

use super::{now_ns, row_to_entry, SqliteBackend, ENTRY_COLS};
use crate::error::{Result, VfsError};
use crate::fs::{FileEntry, FileType};
use crate::storage::blobstore::{
    blob_copy_range, blob_len, blob_put_streaming, blob_read_at, hash_reader,
};

/// What [`SqliteBackend::create_node`] creates.
#[derive(Debug, Clone)]
pub enum NodeKind {
    /// Empty regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link to the given target.
    Symlink(String),
    /// FIFO or socket; the argument is its `S_IFMT` type bits.
    Special(u32),
}

/// `S_IFMT` bits stored with a mode. Besides recording the type of special files, they mark the
/// permission bits as explicit, so a mode of 0 (`open(..., O_CREAT, 0)`) is not mistaken for an
/// entry from before modes were stored.
fn type_marker(kind: FileType) -> u32 {
    match kind {
        // POSIX values, spelled out: libc's constants are `u16` on macOS and missing on Windows
        FileType::Directory => 0o040000,
        FileType::Symlink => 0o120000,
        FileType::File | FileType::Special => 0o100000,
    }
}

/// Attribute changes for [`SqliteBackend::set_attrs`]. `None` leaves a field alone.
#[derive(Debug, Clone, Default)]
pub struct AttrChange {
    /// New permission bits (`0o7777`).
    pub mode: Option<u32>,
    /// New owner; `Some(None)` means "the mounting user".
    pub uid: Option<Option<u32>>,
    /// New group; `Some(None)` means "the mounting user's group".
    pub gid: Option<Option<u32>>,
    /// New access time (ns since the epoch).
    pub atime_ns: Option<i64>,
    /// New modification time (ns since the epoch).
    pub mtime_ns: Option<i64>,
}

/// Metadata applied by [`SqliteBackend::import_entry`].
#[derive(Debug, Clone, Default)]
pub struct ImportMeta {
    pub mode: u32,
    pub mtime_ns: i64,
    pub atime_ns: i64,
    pub ctime_ns: i64,
}

/// `Connection::execute` with a cached prepared statement.
fn exec<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> Result<usize> {
    Ok(conn.prepare_cached(sql)?.execute(params)?)
}

/// SHA-256 of the empty string.
const EMPTY_HASH: [u8; 32] = [
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

fn not_found(what: impl std::fmt::Display) -> VfsError {
    VfsError::NotFound(PathBuf::from(what.to_string()))
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// Run `f` atomically on `conn`. Without batching, in its own IMMEDIATE transaction. With
/// batching (a mount), inside a savepoint of a long-running transaction that the mount commits
/// every few milliseconds ([`SqliteBackend::commit_batch`]): one WAL commit then covers many
/// operations instead of one each.
fn in_tx<T>(
    conn: &Connection,
    batching: bool,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    if batching {
        if conn.is_autocommit() {
            conn.execute_batch("BEGIN IMMEDIATE")?;
        }
        // Cached statements: a mount runs these around every operation.
        exec(conn, "SAVEPOINT op", [])?;
        return match f(conn) {
            Ok(v) => {
                exec(conn, "RELEASE op", [])?;
                Ok(v)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK TO op; RELEASE op");
                Err(e)
            }
        };
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f(conn) {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn entry_by_id(conn: &Connection, id: i64) -> Result<Option<FileEntry>> {
    let mut stmt = conn.prepare_cached(&format!("SELECT {ENTRY_COLS} FROM files WHERE id = ?"))?;
    Ok(stmt.query_row([id], row_to_entry).optional()?)
}

fn entry_by_name(conn: &Connection, parent: i64, name: &str) -> Result<Option<FileEntry>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ENTRY_COLS} FROM files WHERE parent_id = ? AND name = ?"
    ))?;
    Ok(stmt
        .query_row(params![parent, name], row_to_entry)
        .optional()?)
}

fn path_of(conn: &Connection, id: i64) -> Result<String> {
    let mut stmt = conn.prepare_cached("SELECT path FROM paths WHERE file_id = ?")?;
    stmt.query_row([id], |row| row.get(0))
        .optional()?
        .ok_or_else(|| VfsError::Internal(format!("no path for entry {id}")))
}

fn dir_entry(conn: &Connection, id: i64) -> Result<FileEntry> {
    let entry = entry_by_id(conn, id)?.ok_or_else(|| not_found(format!("inode {id}")))?;
    if !entry.is_dir() {
        return Err(VfsError::NotADirectory(PathBuf::from(entry.name)));
    }
    Ok(entry)
}

/// Bump a directory's mtime and ctime (an entry was added, removed or renamed in it).
fn touch_dir(conn: &Connection, id: i64, now: i64) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "UPDATE files SET mtime_ns = ?1, ctime_ns = ?1, modified_at = ?2 WHERE id = ?3",
    )?;
    stmt.execute(params![now, now.div_euclid(1_000_000_000), id])?;
    Ok(())
}

fn mark_fts_dirty(conn: &Connection) -> Result<()> {
    let mut check =
        conn.prepare_cached("SELECT 1 FROM settings WHERE key = 'fts_dirty' AND value = '1'")?;
    if check.exists([])? {
        return Ok(());
    }
    let mut stmt = conn
        .prepare_cached("INSERT OR REPLACE INTO settings (key, value) VALUES ('fts_dirty', '1')")?;
    stmt.execute([])?;
    Ok(())
}

/// Delete the `paths` rows of `path` and everything below it.
fn delete_paths_under(conn: &Connection, path: &str) -> Result<()> {
    let mut stmt =
        conn.prepare_cached("DELETE FROM paths WHERE path = ?1 OR (path > ?2 AND path < ?3)")?;
    stmt.execute(params![path, format!("{path}/"), format!("{path}0")])?;
    Ok(())
}

/// Recreate the `paths` rows below directory `id`, now at `path`.
fn rebuild_paths_below(conn: &Connection, id: i64, path: &str) -> Result<()> {
    let children: Vec<(i64, String, i64)> = {
        let mut stmt =
            conn.prepare_cached("SELECT id, name, file_type FROM files WHERE parent_id = ?")?;
        let rows = stmt
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for (child, name, file_type) in children {
        let child_path = join(path, &name);
        exec(
            conn,
            "INSERT OR REPLACE INTO paths (path, file_id) VALUES (?, ?)",
            params![child_path, child],
        )?;
        if file_type == FileType::Directory.to_i64() {
            rebuild_paths_below(conn, child, &child_path)?;
        }
    }
    Ok(())
}

impl SqliteBackend {
    /// Route content written from now on to this vault's own blob table (see module docs).
    pub fn set_private_writes(&self, on: bool) {
        self.private_writes.store(on, Ordering::Relaxed);
    }

    /// Batch metadata writes into transactions committed by [`commit_batch`](Self::commit_batch)
    /// (set by a mount, whose daemon is the vault's only writer while it runs).
    pub fn set_batching(&self, on: bool) {
        self.batching.store(on, Ordering::Relaxed);
        if !on {
            let _ = self.commit_batch();
        }
    }

    fn batching(&self) -> bool {
        self.batching.load(Ordering::Relaxed)
    }

    /// Set the WAL auto-checkpoint threshold (pages) of the main connection.
    pub fn set_wal_autocheckpoint(&self, pages: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", pages)?;
        Ok(())
    }

    /// Copy committed WAL frames into the vault file without blocking this backend's main
    /// connection (a passive checkpoint on a separate connection).
    pub fn checkpoint_passive(&self) -> Result<()> {
        self.readers.checkpoint()
    }

    /// Commit the open batch transaction, if any.
    pub fn commit_batch(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        if !conn.is_autocommit() {
            conn.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    /// The table holding this vault's own blobs.
    fn local_blob_table(&self) -> &'static str {
        if self.is_shared() {
            "local_blobs"
        } else {
            "contents"
        }
    }

    /// Create tables and indexes that newer code relies on, on vaults of any age.
    pub(super) fn ensure_aux_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_paths_file ON paths(file_id);
             CREATE INDEX IF NOT EXISTS idx_files_parent_type ON files(parent_id, file_type);
             DROP INDEX IF EXISTS idx_files_parent;
             CREATE INDEX IF NOT EXISTS idx_versions_hash ON file_versions(content_hash);
             CREATE INDEX IF NOT EXISTS idx_snapshot_files_hash ON snapshot_files(content_hash);
             CREATE INDEX IF NOT EXISTS idx_snapshot_versions_hash ON snapshot_versions(content_hash);",
        )?;
        if self.is_shared() {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS local_blobs (
                    hash BLOB PRIMARY KEY,
                    data BLOB NOT NULL,
                    size INTEGER NOT NULL
                );",
            )?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ lookups

    /// Entry `name` in directory `parent`.
    pub fn lookup(&self, parent: i64, name: &str) -> Result<Option<FileEntry>> {
        let conn = self.conn.lock().unwrap();
        entry_by_name(&conn, parent, name)
    }

    /// Entry by id (an inode number is the id of its primary row).
    pub fn entry(&self, id: i64) -> Result<Option<FileEntry>> {
        let conn = self.conn.lock().unwrap();
        entry_by_id(&conn, id)
    }

    /// Link count: names of a file, or 2 + subdirectories for a directory.
    pub fn nlink(&self, entry: &FileEntry) -> Result<u32> {
        let conn = self.conn.lock().unwrap();
        Self::nlink_locked(&conn, entry)
    }

    fn nlink_locked(conn: &Connection, entry: &FileEntry) -> Result<u32> {
        if entry.is_dir() {
            let mut stmt = conn.prepare_cached(
                "SELECT COUNT(*) FROM files WHERE parent_id = ? AND file_type = 1",
            )?;
            let n: i64 = stmt.query_row([entry.id], |row| row.get(0))?;
            return Ok(2 + n as u32);
        }
        if entry.ino == 0 {
            return Ok(1);
        }
        let mut stmt = conn.prepare_cached("SELECT COUNT(*) FROM files WHERE ino = ?")?;
        let n: i64 = stmt.query_row([entry.ino], |row| row.get(0))?;
        Ok(n.max(1) as u32)
    }

    /// Path of an entry (as kept in the `paths` table).
    pub fn path_of(&self, id: i64) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        path_of(&conn, id)
    }

    // ------------------------------------------------------------------ namespace

    /// Create a file, directory or symlink `name` in `parent`.
    pub fn create_node(
        &self,
        parent: i64,
        name: &str,
        kind: NodeKind,
        mode: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<FileEntry> {
        let empty = if matches!(kind, NodeKind::File) {
            Some(self.ensure_empty_blob()?)
        } else {
            None
        };
        let conn = self.conn.lock().unwrap();
        in_tx(&conn, self.batching(), |conn| {
            let parent_entry = dir_entry(conn, parent)?;
            let parent_path = path_of(conn, parent_entry.id)?;
            let path = join(&parent_path, name);
            if entry_by_name(conn, parent, name)?.is_some() {
                return Err(VfsError::AlreadyExists(PathBuf::from(path)));
            }
            let now = now_ns();
            let secs = now.div_euclid(1_000_000_000);
            let (file_type, hash, size, target) = match &kind {
                NodeKind::File => (FileType::File, empty.map(|h| h.to_vec()), 0i64, None),
                NodeKind::Dir => (FileType::Directory, None, 0, None),
                NodeKind::Symlink(t) => (FileType::Symlink, None, t.len() as i64, Some(t.clone())),
                NodeKind::Special(_) => (FileType::Special, None, 0, None),
            };
            let type_bits = match &kind {
                NodeKind::Special(bits) => bits & 0o170000,
                _ => type_marker(file_type),
            };
            exec(
                conn,
                "INSERT INTO files (parent_id, name, file_type, content_hash, size, created_at,
                     modified_at, mode, uid, gid, mtime_ns, ctime_ns, atime_ns, link_target)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?10, ?10, ?11)",
                params![
                    parent,
                    name,
                    file_type.to_i64(),
                    hash,
                    size,
                    secs,
                    ((mode & 0o7777) | type_bits) as i64,
                    uid.map(|v| v as i64),
                    gid.map(|v| v as i64),
                    now,
                    target
                ],
            )?;
            let id = conn.last_insert_rowid();
            exec(
                conn,
                "INSERT INTO paths (path, file_id) VALUES (?, ?)",
                params![path, id],
            )?;
            touch_dir(conn, parent, now)?;
            if file_type == FileType::File {
                mark_fts_dirty(conn)?;
            }
            entry_by_id(conn, id)?.ok_or_else(|| not_found(id))
        })
    }

    /// Remove `name` from `parent`: a file or symlink (`dir == false`, like unlink(2)) or an
    /// empty directory (`dir == true`, like rmdir(2)). Returns the removed entry; its content
    /// hash may now be unreferenced (see [`reclaim_if_unreferenced`](Self::reclaim_if_unreferenced)).
    pub fn remove_node(&self, parent: i64, name: &str, dir: bool) -> Result<FileEntry> {
        let removed = {
            let conn = self.conn.lock().unwrap();
            in_tx(&conn, self.batching(), |conn| {
                let entry = entry_by_name(conn, parent, name)?.ok_or_else(|| not_found(name))?;
                match (dir, entry.is_dir()) {
                    (false, true) => return Err(VfsError::NotAFile(PathBuf::from(name))),
                    (true, false) => return Err(VfsError::NotADirectory(PathBuf::from(name))),
                    _ => {}
                }
                Self::remove_entry_locked(conn, &entry)?;
                touch_dir(conn, parent, now_ns())?;
                Ok(entry)
            })?
        };
        if let Some(hash) = removed.content_hash {
            self.reclaim_if_unreferenced(&hash)?;
        }
        Ok(removed)
    }

    /// Remove one name (row) of an entry, keeping hard-link groups consistent.
    fn remove_entry_locked(conn: &Connection, entry: &FileEntry) -> Result<()> {
        if entry.is_dir() {
            let mut stmt =
                conn.prepare_cached("SELECT 1 FROM files WHERE parent_id = ? LIMIT 1")?;
            if stmt.exists([entry.id])? {
                return Err(VfsError::NotEmpty(PathBuf::from(&entry.name)));
            }
        }
        let now = now_ns();
        if entry.ino != 0 {
            let others: Vec<i64> = {
                let mut stmt = conn
                    .prepare_cached("SELECT id FROM files WHERE ino = ? AND id != ? ORDER BY id")?;
                let rows = stmt
                    .query_map(params![entry.ino, entry.id], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            if !others.is_empty() {
                exec(
                    conn,
                    "UPDATE files SET ctime_ns = ?1 WHERE ino = ?2",
                    params![now, entry.ino],
                )?;
                if entry.id == entry.ino {
                    // Keep the primary row (its id is the inode number): move it into the place
                    // of another name and drop that name's row instead.
                    let other =
                        entry_by_id(conn, others[0])?.ok_or_else(|| not_found(others[0]))?;
                    let other_path = path_of(conn, other.id)?;
                    exec(conn, "DELETE FROM paths WHERE file_id = ?", [other.id])?;
                    exec(conn, "DELETE FROM files WHERE id = ?", [other.id])?;
                    exec(conn, "DELETE FROM paths WHERE file_id = ?", [entry.id])?;
                    exec(
                        conn,
                        "UPDATE files SET parent_id = ?, name = ? WHERE id = ?",
                        params![other.parent_id, other.name, entry.id],
                    )?;
                    exec(
                        conn,
                        "INSERT INTO paths (path, file_id) VALUES (?, ?)",
                        params![other_path, entry.id],
                    )?;
                    return Ok(());
                }
            }
        }
        exec(conn, "DELETE FROM paths WHERE file_id = ?", [entry.id])?;
        mark_fts_dirty(conn)?;
        exec(conn, "DELETE FROM files WHERE id = ?", [entry.id])?;
        Ok(())
    }

    /// rename(2): move `parent/name` to `new_parent/new_name`, atomically replacing a
    /// compatible destination. Returns the replaced entry, if any.
    pub fn rename_node(
        &self,
        parent: i64,
        name: &str,
        new_parent: i64,
        new_name: &str,
        noreplace: bool,
    ) -> Result<Option<FileEntry>> {
        let replaced = {
            let conn = self.conn.lock().unwrap();
            in_tx(&conn, self.batching(), |conn| {
                let src = entry_by_name(conn, parent, name)?.ok_or_else(|| not_found(name))?;
                let dst_dir = dir_entry(conn, new_parent)?;
                if parent == new_parent && name == new_name {
                    return Ok(None);
                }
                if src.is_dir() {
                    // A directory cannot move below itself.
                    let mut cur = Some(dst_dir.id);
                    while let Some(id) = cur {
                        if id == src.id {
                            return Err(VfsError::InvalidInput(format!(
                                "cannot move '{name}' into itself"
                            )));
                        }
                        cur = entry_by_id(conn, id)?.and_then(|e| e.parent_id);
                    }
                }
                let dst = entry_by_name(conn, new_parent, new_name)?;
                if let Some(dst) = &dst {
                    if noreplace {
                        return Err(VfsError::AlreadyExists(PathBuf::from(new_name)));
                    }
                    if dst.id == src.id || (dst.inode() == src.inode() && !src.is_dir()) {
                        // Two names of the same inode: rename(2) does nothing.
                        return Ok(None);
                    }
                    match (src.is_dir(), dst.is_dir()) {
                        (false, true) => return Err(VfsError::NotAFile(PathBuf::from(new_name))),
                        (true, false) => {
                            return Err(VfsError::NotADirectory(PathBuf::from(new_name)))
                        }
                        _ => {}
                    }
                    Self::remove_entry_locked(conn, dst)?;
                }
                let old_path = path_of(conn, src.id)?;
                let new_path = join(&path_of(conn, new_parent)?, new_name);
                let now = now_ns();
                exec(
                    conn,
                    "UPDATE files SET parent_id = ?, name = ?, ctime_ns = ? WHERE id = ?",
                    params![new_parent, new_name, now, src.id],
                )?;
                delete_paths_under(conn, &old_path)?;
                exec(
                    conn,
                    "INSERT INTO paths (path, file_id) VALUES (?, ?)",
                    params![new_path, src.id],
                )?;
                if src.is_dir() {
                    rebuild_paths_below(conn, src.id, &new_path)?;
                }
                touch_dir(conn, parent, now)?;
                if new_parent != parent {
                    touch_dir(conn, new_parent, now)?;
                }
                mark_fts_dirty(conn)?;
                Ok(dst)
            })?
        };
        if let Some(hash) = replaced.as_ref().and_then(|e| e.content_hash) {
            self.reclaim_if_unreferenced(&hash)?;
        }
        Ok(replaced)
    }

    /// link(2): add the name `new_parent/new_name` for inode `ino`. Returns the new name's
    /// entry (whose [`inode`](FileEntry::inode) is `ino`).
    pub fn link_node(&self, ino: i64, new_parent: i64, new_name: &str) -> Result<FileEntry> {
        let conn = self.conn.lock().unwrap();
        in_tx(&conn, self.batching(), |conn| {
            let src = entry_by_id(conn, ino)?.ok_or_else(|| not_found(format!("inode {ino}")))?;
            if src.is_dir() {
                return Err(VfsError::PermissionDenied(
                    "hard links to directories are not allowed".to_string(),
                ));
            }
            dir_entry(conn, new_parent)?;
            let path = join(&path_of(conn, new_parent)?, new_name);
            if entry_by_name(conn, new_parent, new_name)?.is_some() {
                return Err(VfsError::AlreadyExists(PathBuf::from(path)));
            }
            let group = src.inode();
            let now = now_ns();
            exec(
                conn,
                "UPDATE files SET ino = ?1, ctime_ns = ?2 WHERE id = ?1 OR ino = ?1",
                params![group, now],
            )?;
            exec(
                conn,
                "INSERT INTO files (parent_id, name, file_type, content_hash, size, created_at,
                     modified_at, mode, uid, gid, mtime_ns, ctime_ns, atime_ns, ino, link_target)
                 SELECT ?1, ?2, file_type, content_hash, size, created_at, modified_at, mode, uid,
                     gid, mtime_ns, ctime_ns, atime_ns, ino, link_target
                 FROM files WHERE id = ?3",
                params![new_parent, new_name, group],
            )?;
            let id = conn.last_insert_rowid();
            exec(
                conn,
                "INSERT INTO paths (path, file_id) VALUES (?, ?)",
                params![path, id],
            )?;
            touch_dir(conn, new_parent, now)?;
            entry_by_id(conn, id)?.ok_or_else(|| not_found(id))
        })
    }

    /// Change inode attributes (applies to every name of a hard-linked file). Always bumps
    /// ctime. Returns the updated entry for `ino`.
    pub fn set_attrs(&self, ino: i64, change: &AttrChange) -> Result<FileEntry> {
        let conn = self.conn.lock().unwrap();
        in_tx(&conn, self.batching(), |conn| {
            let mut sets = vec!["ctime_ns = ?1".to_string()];
            let mut values: Vec<rusqlite::types::Value> = vec![now_ns().into()];
            // `set` is an assignment with one `?` for the value
            let mut push = |set: &str, v: rusqlite::types::Value| {
                values.push(v);
                sets.push(set.replace('?', &format!("?{}", values.len())));
            };
            if let Some(mode) = change.mode {
                // keep the S_IFMT bits of special files
                push(
                    "mode = (CASE WHEN mode & ~4095 = 0 THEN 32768 ELSE mode & ~4095 END) | ?",
                    ((mode & 0o7777) as i64).into(),
                );
            }
            if let Some(uid) = change.uid {
                push("uid = ?", uid.map(|v| v as i64).into());
            }
            if let Some(gid) = change.gid {
                push("gid = ?", gid.map(|v| v as i64).into());
            }
            if let Some(atime) = change.atime_ns {
                push("atime_ns = ?", atime.into());
            }
            if let Some(mtime) = change.mtime_ns {
                push("mtime_ns = ?", mtime.into());
                push("modified_at = ?", mtime.div_euclid(1_000_000_000).into());
            }
            values.push(ino.into());
            let n = values.len();
            let sql = format!(
                "UPDATE files SET {} WHERE id = ?{n} OR ino = ?{n}",
                sets.join(", ")
            );
            let changed = exec(conn, &sql, rusqlite::params_from_iter(values))?;
            if changed == 0 {
                return Err(not_found(format!("inode {ino}")));
            }
            entry_by_id(conn, ino)?.ok_or_else(|| not_found(ino))
        })
    }

    /// Point inode `ino` (every name of it) at new content. `mtime_ns` is the modification time
    /// to record (the time of the last write, or one set explicitly with utimens). With
    /// `history`, the new content is also recorded as a file version.
    pub fn set_content(
        &self,
        ino: i64,
        hash: &[u8; 32],
        size: u64,
        mtime_ns: i64,
        history: bool,
    ) -> Result<()> {
        let old = {
            let conn = self.conn.lock().unwrap();
            in_tx(&conn, self.batching(), |conn| {
                let old = entry_by_id(conn, ino)?.ok_or_else(|| not_found(ino))?;
                exec(
                    conn,
                    "UPDATE files SET content_hash = ?1, size = ?2, mtime_ns = ?3,
                         modified_at = ?4, ctime_ns = ?5
                     WHERE id = ?6 OR ino = ?6",
                    params![
                        hash.as_slice(),
                        size as i64,
                        mtime_ns,
                        mtime_ns.div_euclid(1_000_000_000),
                        now_ns(),
                        ino
                    ],
                )?;
                if history {
                    exec(conn,
                        "INSERT INTO file_versions (file_id, version_number, content_hash, size, created_at)
                         SELECT ?1, COALESCE(MAX(version_number), 0) + 1, ?2, ?3, ?4
                         FROM file_versions WHERE file_id = ?1",
                        params![
                            ino,
                            hash.as_slice(),
                            size as i64,
                            chrono::Utc::now().timestamp()
                        ],
                    )?;
                }
                mark_fts_dirty(conn)?;
                Ok(old)
            })?
        };
        if let Some(old_hash) = old.content_hash {
            if &old_hash != hash {
                self.reclaim_if_unreferenced(&old_hash)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ content

    /// SHA-256 of empty content, stored once (and never reclaimed).
    fn ensure_empty_blob(&self) -> Result<[u8; 32]> {
        if self.empty_blob_stored.load(Ordering::Relaxed) {
            return Ok(EMPTY_HASH);
        }
        let mut empty = std::io::Cursor::new(Vec::new());
        let h = self.store_blob(&mut empty, 0, None)?;
        self.empty_blob_stored.store(true, Ordering::Relaxed);
        Ok(h)
    }

    /// Store content read from `reader` (`size` bytes, from its current position) and return
    /// its hash. Hashes in one pass and stores in a second, chunk by chunk, so memory stays
    /// bounded whatever the size. If `hash` is given, the first pass is skipped.
    pub fn store_blob(
        &self,
        reader: &mut dyn ReadSeek,
        size: u64,
        hash: Option<[u8; 32]>,
    ) -> Result<[u8; 32]> {
        let start = reader.stream_position()?;
        let hash = match hash {
            Some(h) => h,
            None => {
                let (h, n) = hash_reader(&mut (&mut *reader).take(size))?;
                if n != size {
                    return Err(VfsError::Internal(format!(
                        "short read while hashing: {n} of {size} bytes"
                    )));
                }
                h
            }
        };
        if self.blob_size(&hash)?.is_some() {
            return Ok(hash);
        }
        reader.seek(SeekFrom::Start(start))?;
        let private = self.private_writes.load(Ordering::Relaxed);
        match &self.blobs {
            Some(blobs) if !private => blobs.put_from_reader(&hash, reader, size)?,
            _ => {
                let conn = self.conn.lock().unwrap();
                blob_put_streaming(&conn, self.local_blob_table(), &hash, reader, size, false)?;
            }
        }
        Ok(hash)
    }

    /// Store `data` (small content held in memory) and return its hash. Like
    /// [`store_blob`](Self::store_blob), without the streaming passes. If `hash` is given, it
    /// must be the SHA-256 of `data`.
    pub fn store_blob_bytes(&self, data: &[u8], hash: Option<[u8; 32]>) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let hash: [u8; 32] = hash.unwrap_or_else(|| Sha256::digest(data).into());
        if data.is_empty() {
            return self.ensure_empty_blob();
        }
        let private = self.private_writes.load(Ordering::Relaxed);
        let conn = self.conn.lock().unwrap();
        if blob_len(&conn, self.local_blob_table(), &hash)?.is_some() {
            return Ok(hash);
        }
        if let Some(blobs) = &self.blobs {
            if blobs.len_of(&hash)?.is_some() {
                return Ok(hash);
            }
            if !private {
                drop(conn);
                blobs.put_from_reader(&hash, &mut &data[..], data.len() as u64)?;
                return Ok(hash);
            }
        }
        exec(
            &conn,
            &format!(
                "INSERT OR IGNORE INTO {} (hash, data, size) VALUES (?, ?, ?)",
                self.local_blob_table()
            ),
            params![hash.as_slice(), data, data.len() as i64],
        )?;
        Ok(hash)
    }

    /// Size of a stored blob, looking in this vault's own table, then the shared store.
    pub fn blob_size(&self, hash: &[u8; 32]) -> Result<Option<u64>> {
        {
            let conn = self.conn.lock().unwrap();
            if let Some(n) = blob_len(&conn, self.local_blob_table(), hash)? {
                return Ok(Some(n));
            }
        }
        match &self.blobs {
            Some(blobs) => blobs.len_of(hash),
            None => Ok(None),
        }
    }

    /// Ranged read of a blob: up to `buf.len()` bytes from `offset`. Returns bytes read.
    pub fn read_blob_at(&self, hash: &[u8; 32], offset: u64, buf: &mut [u8]) -> Result<usize> {
        let table = self.local_blob_table();
        if let Some(n) = self
            .readers
            .with(|c| blob_read_at(c, table, hash, offset, buf))?
        {
            return Ok(n);
        }
        if let Some(blobs) = &self.blobs {
            if let Some(n) = blobs.read_at(hash, offset, buf)? {
                return Ok(n);
            }
        }
        {
            // Stored in the open batch transaction, not committed yet.
            let conn = self.conn.lock().unwrap();
            if let Some(n) = blob_read_at(&conn, table, hash, offset, buf)? {
                return Ok(n);
            }
        }
        Err(VfsError::Internal(format!(
            "content not found: {}",
            hex::encode(hash)
        )))
    }

    /// Copy `len` bytes of blob `hash` from `offset` into `out` (at the same offset) in one
    /// linear pass. Use this rather than repeated [`read_blob_at`](Self::read_blob_at) calls
    /// for large blobs. Returns the bytes copied.
    pub fn copy_blob_range(
        &self,
        hash: &[u8; 32],
        offset: u64,
        len: u64,
        out: &std::fs::File,
    ) -> Result<u64> {
        let table = self.local_blob_table();
        if let Some(n) = self
            .readers
            .with(|c| blob_copy_range(c, table, hash, offset, len, out))?
        {
            return Ok(n);
        }
        if let Some(blobs) = &self.blobs {
            if let Some(n) = blobs.copy_range(hash, offset, len, out)? {
                return Ok(n);
            }
        }
        {
            // Stored in the open batch transaction, not committed yet.
            let conn = self.conn.lock().unwrap();
            if let Some(n) = blob_copy_range(&conn, table, hash, offset, len, out)? {
                return Ok(n);
            }
        }
        Err(VfsError::Internal(format!(
            "content not found: {}",
            hex::encode(hash)
        )))
    }

    /// Mark a blob as in use by an open file, so it survives the file being unlinked or
    /// rewritten until [`unpin_blob`](Self::unpin_blob).
    pub fn pin_blob(&self, hash: &[u8; 32]) {
        *self.pins.lock().unwrap().entry(*hash).or_insert(0) += 1;
    }

    /// Release a pin taken with [`pin_blob`](Self::pin_blob), reclaiming the blob if it became
    /// unreferenced meanwhile.
    pub fn unpin_blob(&self, hash: &[u8; 32]) -> Result<()> {
        let last = {
            let mut pins = self.pins.lock().unwrap();
            match pins.get_mut(hash) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    false
                }
                Some(_) => {
                    pins.remove(hash);
                    true
                }
                None => false,
            }
        };
        if last && self.deferred_reclaim.lock().unwrap().remove(hash) {
            self.reclaim_if_unreferenced(hash)?;
        }
        Ok(())
    }

    /// Delete a blob from this vault's own table if nothing in this vault references it any
    /// more (files, versions, snapshots) and no open file has it pinned. Blobs in the shared
    /// store are left to store-wide GC.
    pub fn reclaim_if_unreferenced(&self, hash: &[u8; 32]) -> Result<()> {
        if *hash == EMPTY_HASH {
            return Ok(());
        }
        if self.pins.lock().unwrap().contains_key(hash) {
            self.deferred_reclaim.lock().unwrap().insert(*hash);
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let referenced: bool = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM files WHERE content_hash = ?1)
                     OR EXISTS(SELECT 1 FROM file_versions WHERE content_hash = ?1)
                     OR EXISTS(SELECT 1 FROM snapshot_files WHERE content_hash = ?1)
                     OR EXISTS(SELECT 1 FROM snapshot_versions WHERE content_hash = ?1)",
            )?
            .query_row([hash.as_slice()], |row| row.get(0))?;
        if !referenced {
            exec(
                &conn,
                &format!("DELETE FROM {} WHERE hash = ?", self.local_blob_table()),
                [hash.as_slice()],
            )?;
        }
        Ok(())
    }

    /// Delete every blob in this vault's own table that nothing references (used by `gc`).
    /// Returns (blobs, bytes) deleted, or that would be deleted with `dry_run`.
    pub fn gc_local_blobs(&self, dry_run: bool) -> Result<(u64, u64)> {
        if !self.is_shared() {
            return Ok((0, 0));
        }
        let conn = self.conn.lock().unwrap();
        let where_clause = "WHERE hash NOT IN (SELECT content_hash FROM files WHERE content_hash IS NOT NULL)
             AND hash NOT IN (SELECT content_hash FROM file_versions)
             AND hash NOT IN (SELECT content_hash FROM snapshot_files WHERE content_hash IS NOT NULL)
             AND hash NOT IN (SELECT content_hash FROM snapshot_versions)";
        let (n, bytes): (i64, i64) = conn.query_row(
            &format!("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM local_blobs {where_clause}"),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if !dry_run {
            exec(
                &conn,
                &format!("DELETE FROM local_blobs {where_clause}"),
                [],
            )?;
        }
        Ok((n as u64, bytes as u64))
    }

    /// SQLite's `data_version` for this connection: changes when another connection (another
    /// process) commits to the vault.
    pub fn data_version(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let v = conn
            .prepare_cached("PRAGMA data_version")?
            .query_row([], |row| row.get(0))?;
        Ok(v)
    }

    /// Return free pages to the filesystem (cheap no-op unless the vault uses incremental
    /// auto-vacuum) and checkpoint the WAL. Called when a mount ends.
    pub fn compact_light(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    // ------------------------------------------------------------------ import

    /// Begin a long-running import transaction (see [`import_entry`](Self::import_entry)).
    /// In shared-blob vaults the shared store gets a batch transaction too; blobs are always
    /// committed before the metadata that references them.
    pub fn import_begin(&self) -> Result<()> {
        if let Some(blobs) = &self.blobs {
            blobs.begin_batch()?;
        }
        if let Err(e) = self.conn.lock().unwrap().execute_batch("BEGIN IMMEDIATE") {
            if let Some(blobs) = &self.blobs {
                blobs.rollback_batch();
            }
            return Err(e.into());
        }
        Ok(())
    }

    /// Commit the import transaction (blobs first).
    pub fn import_commit(&self) -> Result<()> {
        if let Some(blobs) = &self.blobs {
            blobs.commit_batch()?;
        }
        let conn = self.conn.lock().unwrap();
        mark_fts_dirty(&conn)?;
        conn.execute_batch("COMMIT")?;
        Ok(())
    }

    /// Roll back the import transaction.
    pub fn import_rollback(&self) {
        let _ = self.conn.lock().unwrap().execute_batch("ROLLBACK");
        if let Some(blobs) = &self.blobs {
            blobs.rollback_batch();
        }
    }

    /// Create or update `name` in directory `parent` from an imported file, keeping its mode
    /// and times. Must run inside [`import_begin`](Self::import_begin). `content` is the stored
    /// blob's hash and size for files, `None` for directories and symlinks. Replaces an
    /// existing entry of a different type. Returns the entry id.
    #[allow(clippy::too_many_arguments)]
    pub fn import_entry(
        &self,
        parent: i64,
        name: &str,
        path: &str,
        kind: FileType,
        content: Option<([u8; 32], u64)>,
        link_target: Option<&str>,
        meta: &ImportMeta,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let existing = entry_by_name(&conn, parent, name)?;
        let (hash, size) = match (kind, content) {
            (FileType::File, Some((h, n))) => (Some(h.to_vec()), n as i64),
            (FileType::Symlink, _) => (None, link_target.map_or(0, |t| t.len() as i64)),
            _ => (None, 0),
        };
        let secs = meta.mtime_ns.div_euclid(1_000_000_000);
        let mode = (meta.mode & 0o7777) | type_marker(kind);
        if let Some(e) = existing {
            if e.file_type == kind && kind == FileType::Directory {
                exec(
                    &conn,
                    "UPDATE files SET mode = ?, mtime_ns = ?, ctime_ns = ?, atime_ns = ?,
                         modified_at = ? WHERE id = ?",
                    params![
                        mode as i64,
                        meta.mtime_ns,
                        meta.ctime_ns,
                        meta.atime_ns,
                        secs,
                        e.id
                    ],
                )?;
                return Ok(e.id);
            }
            if e.file_type == kind && e.ino == 0 {
                exec(
                    &conn,
                    "UPDATE files SET content_hash = ?, size = ?, mode = ?, mtime_ns = ?,
                         ctime_ns = ?, atime_ns = ?, modified_at = ?, link_target = ? WHERE id = ?",
                    params![
                        hash,
                        size,
                        mode as i64,
                        meta.mtime_ns,
                        meta.ctime_ns,
                        meta.atime_ns,
                        secs,
                        link_target,
                        e.id
                    ],
                )?;
                return Ok(e.id);
            }
            Self::remove_subtree_locked(&conn, &e)?;
        }
        exec(
            &conn,
            "INSERT INTO files (parent_id, name, file_type, content_hash, size, created_at,
                 modified_at, mode, mtime_ns, ctime_ns, atime_ns, link_target)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                parent,
                name,
                kind.to_i64(),
                hash,
                size,
                chrono::Utc::now().timestamp(),
                secs,
                mode as i64,
                meta.mtime_ns,
                meta.ctime_ns,
                meta.atime_ns,
                link_target
            ],
        )?;
        let id = conn.last_insert_rowid();
        exec(
            &conn,
            "INSERT OR REPLACE INTO paths (path, file_id) VALUES (?, ?)",
            params![path, id],
        )?;
        Ok(id)
    }

    /// Within an import: make `parent/name` another name of inode `ino` (a hard link found in
    /// the source tree). Replaces whatever is at that name.
    /// Returns whether anything changed.
    pub fn import_link(&self, ino: i64, parent: i64, name: &str, path: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        if let Some(e) = entry_by_name(&conn, parent, name)? {
            if e.inode() == ino {
                return Ok(false);
            }
            Self::remove_subtree_locked(&conn, &e)?;
        }
        exec(
            &conn,
            "UPDATE files SET ino = ?1 WHERE id = ?1 OR ino = ?1",
            [ino],
        )?;
        exec(
            &conn,
            "INSERT INTO files (parent_id, name, file_type, content_hash, size, created_at,
                 modified_at, mode, uid, gid, mtime_ns, ctime_ns, atime_ns, ino, link_target)
             SELECT ?1, ?2, file_type, content_hash, size, created_at, modified_at, mode, uid,
                 gid, mtime_ns, ctime_ns, atime_ns, ino, link_target
             FROM files WHERE id = ?3",
            params![parent, name, ino],
        )?;
        let id = conn.last_insert_rowid();
        exec(
            &conn,
            "INSERT OR REPLACE INTO paths (path, file_id) VALUES (?, ?)",
            params![path, id],
        )?;
        Ok(true)
    }

    /// Remove `parent/name` and everything below it, in one transaction, reclaiming private
    /// blobs nothing references any more.
    pub fn remove_tree(&self, parent: i64, name: &str) -> Result<()> {
        let hashes = {
            let conn = self.conn.lock().unwrap();
            in_tx(&conn, self.batching(), |conn| {
                let entry = entry_by_name(conn, parent, name)?.ok_or_else(|| not_found(name))?;
                let mut hashes = Vec::new();
                Self::collect_hashes(conn, &entry, &mut hashes)?;
                Self::remove_subtree_locked(conn, &entry)?;
                touch_dir(conn, parent, now_ns())?;
                Ok(hashes)
            })?
        };
        let mut seen = std::collections::HashSet::new();
        for h in hashes {
            if seen.insert(h) {
                self.reclaim_if_unreferenced(&h)?;
            }
        }
        Ok(())
    }

    fn collect_hashes(conn: &Connection, entry: &FileEntry, out: &mut Vec<[u8; 32]>) -> Result<()> {
        if let Some(h) = entry.content_hash {
            out.push(h);
        }
        if entry.is_dir() {
            let children: Vec<FileEntry> = {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {ENTRY_COLS} FROM files WHERE parent_id = ?"
                ))?;
                let rows = stmt
                    .query_map([entry.id], row_to_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for child in &children {
                Self::collect_hashes(conn, child, out)?;
            }
        }
        Ok(())
    }

    /// Within an import: remove an entry and everything below it.
    pub fn import_remove(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        if let Some(e) = entry_by_id(&conn, id)? {
            Self::remove_subtree_locked(&conn, &e)?;
        }
        Ok(())
    }

    fn remove_subtree_locked(conn: &Connection, entry: &FileEntry) -> Result<()> {
        if entry.is_dir() {
            let children: Vec<FileEntry> = {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {ENTRY_COLS} FROM files WHERE parent_id = ?"
                ))?;
                let rows = stmt
                    .query_map([entry.id], row_to_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for child in &children {
                Self::remove_subtree_locked(conn, child)?;
            }
        }
        Self::remove_entry_locked(conn, entry)
    }
}

/// `Read + Seek`, as a trait object.
pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageMode;
    use std::io::Cursor;

    fn backend(mode: StorageMode) -> (tempfile::TempDir, SqliteBackend) {
        let dir = tempfile::tempdir().unwrap();
        let vaults = dir.path().join("vaults");
        std::fs::create_dir_all(&vaults).unwrap();
        let b = SqliteBackend::open_with_mode(&vaults.join("t.avfs"), mode).unwrap();
        (dir, b)
    }

    fn write(b: &SqliteBackend, ino: i64, data: &[u8]) {
        let mut c = Cursor::new(data.to_vec());
        let h = b.store_blob(&mut c, data.len() as u64, None).unwrap();
        b.set_content(ino, &h, data.len() as u64, now_ns(), false)
            .unwrap();
    }

    fn read(b: &SqliteBackend, ino: i64) -> Vec<u8> {
        let e = b.entry(ino).unwrap().unwrap();
        let mut buf = vec![0u8; e.size as usize];
        let n = b
            .read_blob_at(&e.content_hash.unwrap(), 0, &mut buf)
            .unwrap();
        buf.truncate(n);
        buf
    }

    #[test]
    fn hard_links_share_content_and_survive_unlinking_the_primary() {
        for mode in [StorageMode::SingleFile, StorageMode::SharedBlob] {
            let (_d, b) = backend(mode);
            let f = b
                .create_node(1, "a", NodeKind::File, 0o644, None, None)
                .unwrap();
            write(&b, f.id, b"one");
            let l = b.link_node(f.id, 1, "b").unwrap();
            assert_eq!(l.inode(), f.id);
            assert_eq!(b.nlink(&l).unwrap(), 2);
            write(&b, f.id, b"two");
            assert_eq!(read(&b, l.id), b"two");

            // unlink the primary name: the inode survives under "b", same inode number
            b.remove_node(1, "a", false).unwrap();
            let b_entry = b.lookup(1, "b").unwrap().unwrap();
            assert_eq!(b_entry.inode(), f.id);
            assert_eq!(b.nlink(&b_entry).unwrap(), 1);
            assert_eq!(read(&b, f.id), b"two");
            assert_eq!(b.path_of(b_entry.id).unwrap(), "/b");
            assert!(b.lookup(1, "a").unwrap().is_none());
        }
    }

    #[test]
    fn ids_are_never_reused() {
        let (_d, b) = backend(StorageMode::SingleFile);
        let f = b
            .create_node(1, "x", NodeKind::File, 0o644, None, None)
            .unwrap();
        b.remove_node(1, "x", false).unwrap();
        let g = b
            .create_node(1, "y", NodeKind::File, 0o644, None, None)
            .unwrap();
        assert!(g.id > f.id);
    }

    #[test]
    fn rename_replaces_atomically_and_fixes_paths() {
        let (_d, b) = backend(StorageMode::SharedBlob);
        let d = b
            .create_node(1, "d", NodeKind::Dir, 0o755, None, None)
            .unwrap();
        let f = b
            .create_node(d.id, "f", NodeKind::File, 0o600, None, None)
            .unwrap();
        let t = b
            .create_node(1, "t", NodeKind::Dir, 0o755, None, None)
            .unwrap();
        b.rename_node(1, "d", t.id, "d2", false).unwrap();
        assert_eq!(b.path_of(f.id).unwrap(), "/t/d2/f");
        // dir into its own descendant
        assert!(b.rename_node(t.id, "d2", d.id, "x", false).is_err());
        // file over file
        let g = b
            .create_node(1, "g", NodeKind::File, 0o644, None, None)
            .unwrap();
        write(&b, g.id, b"g");
        let replaced = b.rename_node(1, "g", d.id, "f", false).unwrap().unwrap();
        assert_eq!(replaced.id, f.id);
        assert_eq!(read(&b, b.lookup(d.id, "f").unwrap().unwrap().id), b"g");
        assert!(b.rename_node(d.id, "f", 1, "t", true).is_err());
    }

    #[test]
    fn private_blobs_are_reclaimed_when_unreferenced() {
        let (_d, b) = backend(StorageMode::SharedBlob);
        b.set_private_writes(true);
        let f = b
            .create_node(1, "f", NodeKind::File, 0o644, None, None)
            .unwrap();
        write(&b, f.id, b"first version");
        let h1 = b.entry(f.id).unwrap().unwrap().content_hash.unwrap();
        b.pin_blob(&h1);
        write(&b, f.id, b"second version");
        // pinned: still readable
        let mut buf = [0u8; 5];
        assert_eq!(b.read_blob_at(&h1, 0, &mut buf).unwrap(), 5);
        b.unpin_blob(&h1).unwrap();
        assert!(b.blob_size(&h1).unwrap().is_none());
        assert!(b.blobs.as_ref().unwrap().len_of(&h1).unwrap().is_none());
    }

    #[test]
    fn set_attrs_and_symlinks() {
        let (_d, b) = backend(StorageMode::SingleFile);
        let f = b
            .create_node(1, "f", NodeKind::File, 0o644, None, None)
            .unwrap();
        let e = b
            .set_attrs(
                f.id,
                &AttrChange {
                    mode: Some(0o755),
                    mtime_ns: Some(1_234_567_890_123_456_789),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(e.perm(), 0o755);
        assert_eq!(
            e.modified_at.timestamp_nanos_opt(),
            Some(1_234_567_890_123_456_789)
        );
        let s = b
            .create_node(1, "s", NodeKind::Symlink("f".into()), 0, None, None)
            .unwrap();
        assert_eq!(s.link_target.as_deref(), Some("f"));
        assert!(s.is_symlink());
    }

    #[test]
    fn ranged_reads_of_large_blobs() {
        let (_d, b) = backend(StorageMode::SharedBlob);
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut c = Cursor::new(data.clone());
        let h = b.store_blob(&mut c, data.len() as u64, None).unwrap();
        let mut buf = vec![0u8; 4096];
        let n = b.read_blob_at(&h, 2_000_000, &mut buf).unwrap();
        assert_eq!(n, 4096);
        assert_eq!(&buf[..], &data[2_000_000..2_004_096]);
        let n = b.read_blob_at(&h, 2_999_000, &mut buf).unwrap();
        assert_eq!(n, 1000);
    }
}

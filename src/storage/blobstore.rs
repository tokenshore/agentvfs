//! Shared content-addressed blob store.
//!
//! In shared-blob storage mode, content blobs live once per *store* (a single `blobs.avfs`
//! beside the `vaults/` directory) instead of inside each vault's `.avfs` file. This makes
//! `fork` O(metadata): a forked vault copies only its (small) metadata database and references
//! the same blobs by SHA-256 hash, deduplicated across all vaults in the store.
//!
//! Crash-consistency: callers write a blob here (committed immediately on this connection)
//! *before* recording the referencing metadata in the vault database. A crash in between leaves
//! at most an unreferenced ("orphan") blob, which is harmless and reclaimed by mark-sweep GC —
//! never a dangling reference.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

use super::readers::ReaderPool;
use crate::error::{Result, VfsError};

/// Process-global registry of open blob stores, so every vault in a store shares one handle.
/// Weak references let a store drop once no vault holds it.
static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<BlobStore>>>> = OnceLock::new();

/// A shared content-addressed blob store backed by its own SQLite database.
pub struct BlobStore {
    conn: Mutex<Connection>,
    #[allow(dead_code)]
    path: PathBuf,
    /// Connections for concurrent ranged reads of committed blobs.
    readers: ReaderPool,
}

impl BlobStore {
    /// Open (creating if needed) the shared blob store for the store rooted at `base_dir`.
    /// Returns a shared handle from the process-global registry.
    pub fn open_shared(base_dir: &Path) -> Result<Arc<BlobStore>> {
        let path = base_dir.join("blobs.avfs");
        let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = registry.lock().unwrap();

        if let Some(weak) = map.get(&path) {
            if let Some(arc) = weak.upgrade() {
                return Ok(arc);
            }
        }
        let store = Arc::new(BlobStore::open(&path)?);
        map.insert(path, Arc::downgrade(&store));
        // Prune dead entries opportunistically.
        map.retain(|_, w| w.strong_count() > 0);
        Ok(store)
    }

    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.set_prepared_statement_cache_capacity(64);
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS contents (
                hash BLOB PRIMARY KEY,
                data BLOB NOT NULL,
                size INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
            readers: ReaderPool::new(path),
        })
    }

    /// Store content (idempotent by hash) and return its SHA-256 hash. Commits immediately.
    pub fn write(&self, data: &[u8]) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash: [u8; 32] = hasher.finalize().into();
        self.put_raw(hash.as_slice(), data)?;
        Ok(hash)
    }

    /// Read content by hash.
    pub fn read(&self, hash: &[u8; 32]) -> Result<Vec<u8>> {
        self.get_raw(hash.as_slice())?
            .ok_or_else(|| VfsError::Internal("content not found".to_string()))
    }

    /// Whether a blob with the given 32-byte hash exists.
    pub fn exists(&self, hash: &[u8; 32]) -> Result<bool> {
        self.exists_raw(hash.as_slice())
    }

    /// Raw insert keyed by an arbitrary-length hash slice (used by the KV `StorageBackend` API).
    pub fn put_raw(&self, hash: &[u8], data: &[u8]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO contents (hash, data, size, created_at) VALUES (?, ?, ?, ?)",
            params![hash, data, data.len() as i64, Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// Raw lookup by hash slice.
    pub fn get_raw(&self, hash: &[u8]) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT data FROM contents WHERE hash = ?", [hash], |row| {
            row.get(0)
        })
        .optional()
        .map_err(Into::into)
    }

    /// Raw existence check by hash slice.
    pub fn exists_raw(&self, hash: &[u8]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row("SELECT 1 FROM contents WHERE hash = ?", [hash], |_| {
                Ok(true)
            })
            .optional()?
            .unwrap_or(false))
    }

    /// Size of the blob with this hash, if present.
    pub fn len_of(&self, hash: &[u8; 32]) -> Result<Option<u64>> {
        if let Some(n) = self.readers.with(|c| blob_len(c, "contents", hash))? {
            return Ok(Some(n));
        }
        let conn = self.conn.lock().unwrap();
        blob_len(&conn, "contents", hash)
    }

    /// Read up to `buf.len()` bytes of a blob starting at `offset`, without loading the whole
    /// blob. Returns the number of bytes read (0 at or past the end), or `None` if the blob is
    /// not in this store.
    pub fn copy_range(
        &self,
        hash: &[u8; 32],
        offset: u64,
        len: u64,
        out: &std::fs::File,
    ) -> Result<Option<u64>> {
        if let Some(n) = self
            .readers
            .with(|c| blob_copy_range(c, "contents", hash, offset, len, out))?
        {
            return Ok(Some(n));
        }
        let conn = self.conn.lock().unwrap();
        blob_copy_range(&conn, "contents", hash, offset, len, out)
    }

    /// Ranged read of a blob: up to `buf.len()` bytes from `offset`. Returns the bytes read, or
    /// `None` if the blob is not in this store. Committed blobs are read through a pool of
    /// reader connections, so many threads can read at once.
    pub fn read_at(&self, hash: &[u8; 32], offset: u64, buf: &mut [u8]) -> Result<Option<usize>> {
        if let Some(n) = self
            .readers
            .with(|c| blob_read_at(c, "contents", hash, offset, buf))?
        {
            return Ok(Some(n));
        }
        let conn = self.conn.lock().unwrap();
        blob_read_at(&conn, "contents", hash, offset, buf)
    }

    /// Store `size` bytes from `reader` under `hash` (already computed by the caller), streaming
    /// in fixed-size chunks so memory stays bounded. Idempotent.
    pub fn put_from_reader(
        &self,
        hash: &[u8; 32],
        reader: &mut dyn std::io::Read,
        size: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        blob_put_streaming(&conn, "contents", hash, reader, size, true)
    }

    /// Start a batch: later writes on this handle join one transaction until
    /// [`commit_batch`](Self::commit_batch). Used by bulk import.
    pub fn begin_batch(&self) -> Result<()> {
        self.conn.lock().unwrap().execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    /// Commit a batch started with [`begin_batch`](Self::begin_batch).
    pub fn commit_batch(&self) -> Result<()> {
        self.conn.lock().unwrap().execute_batch("COMMIT")?;
        Ok(())
    }

    /// Roll back a batch.
    pub fn rollback_batch(&self) {
        let _ = self.conn.lock().unwrap().execute_batch("ROLLBACK");
    }

    /// Raw delete by hash slice.
    pub fn delete_raw(&self, hash: &[u8]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM contents WHERE hash = ?", [hash])?;
        Ok(())
    }

    /// (blob count, total bytes) across the whole store.
    pub fn stats(&self) -> Result<(u64, u64)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM contents",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(Into::into)
    }

    /// Mark-sweep garbage collection: identify (and unless `dry_run`, delete) every blob whose
    /// hash is not in `live`, skipping blobs created within `grace_secs` (to avoid racing a
    /// concurrent writer that has stored a blob but not yet committed its referencing metadata).
    /// Returns (orphaned blobs, bytes) — the amount deleted, or that would be deleted if dry-run.
    pub fn delete_missing(
        &self,
        live: &HashSet<Vec<u8>>,
        grace_secs: i64,
        dry_run: bool,
    ) -> Result<(u64, u64)> {
        let conn = self.conn.lock().unwrap();
        let cutoff = Utc::now().timestamp() - grace_secs;

        let rows: Vec<(Vec<u8>, i64, i64)> = {
            let mut stmt = conn.prepare("SELECT hash, size, created_at FROM contents")?;
            let collected = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };

        let mut orphans = 0u64;
        let mut bytes = 0u64;
        for (hash, size, created_at) in rows {
            if created_at > cutoff {
                continue; // within grace window
            }
            if !live.contains(&hash) {
                if !dry_run {
                    conn.execute("DELETE FROM contents WHERE hash = ?", [hash.as_slice()])?;
                }
                orphans += 1;
                bytes += size as u64;
            }
        }
        Ok((orphans, bytes))
    }
}

/// Chunk size for streaming blob I/O.
pub(crate) const BLOB_CHUNK: usize = 1 << 20;

/// Size of the blob with `hash` in `table`, if present.
pub(crate) fn blob_len(conn: &Connection, table: &str, hash: &[u8; 32]) -> Result<Option<u64>> {
    let mut stmt = conn.prepare_cached(&format!("SELECT size FROM {table} WHERE hash = ?"))?;
    Ok(stmt
        .query_row([hash.as_slice()], |row| row.get::<_, i64>(0))
        .optional()?
        .map(|v| v as u64))
}

/// Ranged read of a blob in `table` using SQLite incremental blob I/O.
pub(crate) fn blob_read_at(
    conn: &Connection,
    table: &str,
    hash: &[u8; 32],
    offset: u64,
    buf: &mut [u8],
) -> Result<Option<usize>> {
    let rowid: Option<i64> = {
        let mut stmt = conn.prepare_cached(&format!("SELECT rowid FROM {table} WHERE hash = ?"))?;
        stmt.query_row([hash.as_slice()], |row| row.get(0))
            .optional()?
    };
    let Some(rowid) = rowid else {
        return Ok(None);
    };
    let blob = conn.blob_open(rusqlite::DatabaseName::Main, table, "data", rowid, true)?;
    let len = blob.len() as u64;
    if offset >= len {
        return Ok(Some(0));
    }
    let n = std::cmp::min(buf.len() as u64, len - offset) as usize;
    blob.read_at_exact(&mut buf[..n], offset as usize)?;
    Ok(Some(n))
}

/// Copy `len` bytes of the blob `hash` in `table`, starting at `offset`, to `out` at the same
/// offset, through one incremental-blob handle. SQLite walks a blob's overflow-page chain from
/// the start whenever a handle is opened, so reading a large blob in many small handle-per-call
/// pieces is quadratic; one handle per copy keeps it linear. Returns the bytes copied, or `None`
/// if the blob is not in `table`.
pub(crate) fn blob_copy_range(
    conn: &Connection,
    table: &str,
    hash: &[u8; 32],
    offset: u64,
    len: u64,
    out: &std::fs::File,
) -> Result<Option<u64>> {
    let rowid: Option<i64> = {
        let mut stmt = conn.prepare_cached(&format!("SELECT rowid FROM {table} WHERE hash = ?"))?;
        stmt.query_row([hash.as_slice()], |row| row.get(0))
            .optional()?
    };
    let Some(rowid) = rowid else {
        return Ok(None);
    };
    let blob = conn.blob_open(rusqlite::DatabaseName::Main, table, "data", rowid, true)?;
    let end = (blob.len() as u64).min(offset.saturating_add(len));
    let mut buf = vec![0u8; BLOB_CHUNK];
    let mut pos = offset;
    while pos < end {
        let n = ((end - pos) as usize).min(BLOB_CHUNK);
        blob.read_at_exact(&mut buf[..n], pos as usize)?;
        write_all_at(out, &buf[..n], pos)?;
        pos += n as u64;
    }
    Ok(Some(pos.saturating_sub(offset)))
}

/// Write all of `buf` to `out` at `pos`, without moving a shared file cursor where the platform
/// allows it.
fn write_all_at(out: &std::fs::File, buf: &[u8], pos: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        out.write_all_at(buf, pos)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            match out.seek_write(&buf[done..], pos + done as u64) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = out;
        f.seek(SeekFrom::Start(pos))?;
        f.write_all(buf)
    }
}

/// Insert `size` bytes from `reader` as the blob `hash` in `table`, chunk by chunk, unless a blob
/// with that hash already exists. `with_created_at` selects the shared-store layout.
pub(crate) fn blob_put_streaming(
    conn: &Connection,
    table: &str,
    hash: &[u8; 32],
    reader: &mut dyn std::io::Read,
    size: u64,
    with_created_at: bool,
) -> Result<()> {
    if blob_len(conn, table, hash)?.is_some() {
        return Ok(());
    }
    if size > i32::MAX as u64 {
        return Err(VfsError::InvalidInput(format!(
            "file of {size} bytes exceeds the 2 GiB per-file limit of the SQLite blob store"
        )));
    }
    conn.execute_batch("SAVEPOINT blob_put")?;
    let result = (|| -> Result<()> {
        if with_created_at {
            conn.prepare_cached(&format!(
                "INSERT INTO {table} (hash, data, size, created_at) VALUES (?, zeroblob(?), ?, ?)"
            ))?
            .execute(params![
                hash.as_slice(),
                size as i64,
                size as i64,
                Utc::now().timestamp()
            ])?;
        } else {
            conn.prepare_cached(&format!(
                "INSERT INTO {table} (hash, data, size) VALUES (?, zeroblob(?), ?)"
            ))?
            .execute(params![hash.as_slice(), size as i64, size as i64])?;
        }
        let rowid = conn.last_insert_rowid();
        let mut blob = conn.blob_open(rusqlite::DatabaseName::Main, table, "data", rowid, false)?;
        let mut buf = vec![0u8; BLOB_CHUNK.min(size as usize).max(1)];
        let mut written = 0u64;
        while written < size {
            let want = std::cmp::min(buf.len() as u64, size - written) as usize;
            reader.read_exact(&mut buf[..want])?;
            blob.write_at(&buf[..want], written as usize)?;
            written += want as u64;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("RELEASE blob_put")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO blob_put; RELEASE blob_put");
            Err(e)
        }
    }
}

/// SHA-256 of everything `reader` yields, with its length, in bounded memory.
pub(crate) fn hash_reader(reader: &mut dyn std::io::Read) -> Result<([u8; 32], u64)> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hasher.finalize().into(), total))
}

//! A small pool of read-only SQLite connections.
//!
//! A backend's main connection sits behind a mutex, and a mount keeps a write transaction open
//! on it between group commits. Content blobs are immutable once stored (they are keyed by their
//! hash), so reading committed blobs through separate connections is always safe and lets many
//! threads read at once under WAL. A blob that is not visible to a reader (stored in a
//! transaction that has not committed yet) is looked up on the main connection instead.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags};

use crate::error::Result;

/// Connections kept for reuse; more may be open at once while many threads read.
const KEEP: usize = 16;

pub(crate) struct ReaderPool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

impl ReaderPool {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            idle: Mutex::new(Vec::new()),
        }
    }

    fn open(&self) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "query_only", true)?;
        Ok(conn)
    }

    /// Run `f` on an idle reader connection (opening one if none is idle).
    pub(crate) fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = match self.idle.lock().unwrap().pop() {
            Some(c) => c,
            None => self.open()?,
        };
        let result = f(&conn);
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < KEEP {
            idle.push(conn);
        }
        result
    }

    /// Run a passive WAL checkpoint on a connection of its own.
    pub(crate) fn checkpoint(&self) -> Result<()> {
        let conn = Connection::open(&self.path)?;
        conn.pragma_update(None, "busy_timeout", 1000)?;
        conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
        Ok(())
    }
}

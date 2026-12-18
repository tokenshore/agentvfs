//! Attribute conversion utilities for FUSE.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::FileAttr;

use crate::fs::{FileEntry, FileType};

/// Block size reported in `st_blksize`.
pub const BLOCK_SIZE: u32 = 4096;

/// Convert a [`FileEntry`] to a `FileAttr`. `uid`/`gid` are the mounting user's, used for
/// entries without an explicit owner. `size`/`mtime` override the stored values for files with
/// unsaved writes.
pub fn entry_to_attr(
    entry: &FileEntry,
    nlink: u32,
    uid: u32,
    gid: u32,
    size: Option<u64>,
    mtime: Option<SystemTime>,
) -> FileAttr {
    let kind = match entry.file_type {
        FileType::Directory => fuser::FileType::Directory,
        FileType::File => fuser::FileType::RegularFile,
        FileType::Symlink => fuser::FileType::Symlink,
        FileType::Special => special_kind(entry.mode),
    };
    let size = size.unwrap_or(entry.size);
    let mtime = mtime.unwrap_or_else(|| to_system_time(&entry.modified_at));
    FileAttr {
        ino: fuser::INodeNo(entry.inode() as u64),
        size,
        blocks: size.div_ceil(512),
        atime: to_system_time(&entry.atime()),
        mtime,
        ctime: to_system_time(&entry.ctime()),
        crtime: to_system_time(&entry.created_at),
        kind,
        perm: entry.perm() as u16,
        nlink,
        uid: entry.uid.unwrap_or(uid),
        gid: entry.gid.unwrap_or(gid),
        rdev: 0,
        blksize: BLOCK_SIZE,
        flags: 0,
    }
}

// POSIX file-type bits as `u32`, the type FUSE uses for modes. libc's constants have the
// platform's `mode_t` type, which is `u16` on macOS.
pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;

/// FUSE file type for a [`FileType::Special`] entry, from the `S_IFMT` bits of its mode.
pub fn special_kind(mode: u32) -> fuser::FileType {
    match mode & S_IFMT {
        S_IFSOCK => fuser::FileType::Socket,
        S_IFCHR => fuser::FileType::CharDevice,
        S_IFBLK => fuser::FileType::BlockDevice,
        _ => fuser::FileType::NamedPipe,
    }
}

/// Attributes for a negative lookup reply (inode 0 tells the kernel to cache the miss).
pub fn negative_attr() -> FileAttr {
    FileAttr {
        ino: fuser::INodeNo(0),
        size: 0,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: fuser::FileType::RegularFile,
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: BLOCK_SIZE,
        flags: 0,
    }
}

/// Convert a UTC timestamp to `SystemTime`, keeping nanoseconds.
pub fn to_system_time(dt: &chrono::DateTime<chrono::Utc>) -> SystemTime {
    match dt.timestamp_nanos_opt() {
        Some(ns) if ns >= 0 => UNIX_EPOCH + Duration::from_nanos(ns as u64),
        Some(ns) => UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs()),
        None => UNIX_EPOCH,
    }
}

/// Nanoseconds since the epoch for a `SystemTime`.
pub fn system_time_to_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

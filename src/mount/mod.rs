//! FUSE mount support for vfs.
//!
//! This module provides the ability to mount a VFS vault as a real directory
//! using FUSE (Filesystem in Userspace).

mod attr;
mod filesystem;
pub mod util;
mod workers;

pub use filesystem::{
    KernelCacheTracker, MountConfig, VfsFilesystem, SCRATCH_PREFIX, SPILL_MEM_MAX,
};

//! Mount utility helpers shared by commands.

use std::path::Path;
use std::process::Command;

use crate::error::{Result, VfsError};

pub fn unmount_path(mountpoint: &Path, lazy: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut cmd = Command::new(fusermount_binary());
        cmd.arg("-u");
        if lazy {
            cmd.arg("-z");
        }
        cmd
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = Command::new("umount");
        if lazy {
            cmd.arg("-f");
        }
        cmd
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (mountpoint, lazy);
        return Err(VfsError::Internal(
            "unmount is unsupported on this platform".to_string(),
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        cmd.arg(mountpoint);
        // A file manager or indexer that briefly looks at a new mount makes it busy; retry
        // for a couple of seconds before giving up.
        let mut attempt = 0;
        loop {
            let result = cmd
                .output()
                .map_err(|e| VfsError::Internal(format!("failed to run unmount helper: {}", e)))?;
            if result.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&result.stderr);
            attempt += 1;
            if attempt < 10 && stderr.contains("busy") {
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
            return Err(VfsError::Internal(format!(
                "unmount failed: {}",
                stderr.trim()
            )));
        }
    }
}

/// `fusermount3` if installed (libfuse 3), else `fusermount`.
#[cfg(target_os = "linux")]
fn fusermount_binary() -> &'static str {
    let found = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join("fusermount3").is_file())
    });
    if found {
        "fusermount3"
    } else {
        "fusermount"
    }
}

/// Absolute form of `path` without touching the path itself: the parent is canonicalized and
/// the last component appended, so this works on a stale FUSE mount point (whose own `stat`
/// fails with ENOTCONN).
pub fn resolve_mountpoint(path: &Path) -> std::path::PathBuf {
    if let Ok(c) = path.canonicalize() {
        return c;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|p| p.join(name))
            .unwrap_or(abs.clone()),
        _ => abs,
    }
}

/// The mount at `path` as listed in /proc/self/mountinfo: (filesystem type, source).
#[cfg(target_os = "linux")]
pub fn mount_info(path: &Path) -> Option<(String, String)> {
    let target = resolve_mountpoint(path);
    let target = target.to_string_lossy();
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    info.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.get(4).map(|m| unescape_mountinfo(m)) != Some(target.to_string()) {
            return None;
        }
        // After the optional fields: "- fstype source superopts".
        let dash = fields.iter().position(|f| *f == "-")?;
        Some((
            fields.get(dash + 1)?.to_string(),
            unescape_mountinfo(fields.get(dash + 2)?),
        ))
    })
}

/// Whether `path` is currently a mount point (Linux: listed in /proc/self/mountinfo).
pub fn is_mountpoint(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        mount_info(path).is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(m), Some(parent)) = (std::fs::metadata(path), path.parent()) else {
            return false;
        };
        std::fs::metadata(parent).is_ok_and(|p| p.dev() != m.dev())
    }
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo(s: &str) -> String {
    // mountinfo escapes space, tab, newline and backslash as \ooo octal.
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

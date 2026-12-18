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

/// Whether `path` is currently a mount point (Linux: listed in /proc/self/mountinfo).
pub fn is_mountpoint(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(canon) = path.canonicalize() else {
            return false;
        };
        let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return false;
        };
        let target = canon.to_string_lossy();
        info.lines().any(|line| {
            line.split(' ')
                .nth(4)
                .map(unescape_mountinfo)
                .is_some_and(|mp| mp == target)
        })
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

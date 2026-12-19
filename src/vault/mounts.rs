//! Which vaults are mounted, from the kernel's mount table and the mount pidfiles.
//!
//! Every avfs mount carries `avfs:<vault>@<home>` as its source (fsname), where `<home>`
//! identifies the avfs home (`$AVFS_HOME` or `~/.avfs`) the vault lives in, so two homes with
//! a vault of the same name do not see each other's mounts. Checking the mount table, not only
//! the pidfiles, keeps `vault delete` and `mount` safe when a pidfile is missing (a foreground
//! mount with a custom `--pidfile`, say).

use std::path::{Path, PathBuf};

/// A live (or stale) mount of a vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultMount {
    /// Mount point.
    pub mountpoint: PathBuf,
    /// Daemon pid from the mount's pidfile, if it has one and the process is running.
    pub pid: Option<u32>,
}

/// Identifier of an avfs home inside mount sources: its canonical path when that is made of
/// characters safe in a mount option, else a hash of it.
pub fn home_tag(base: &Path) -> String {
    let base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let s = base.to_string_lossy();
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        return s.into_owned();
    }
    // FNV-1a: stable across builds, unlike std's hasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("h{h:016x}")
}

/// Mount source (fsname) for a mount of `vault` from the avfs home `base`.
pub fn mount_source(base: &Path, vault: &str) -> String {
    format!("avfs:{vault}@{}", home_tag(base))
}

/// Vault named by an avfs mount source, if it belongs to the home `base`. Sources without a
/// home (mounts made before homes were recorded) are taken to belong to every home.
pub fn vault_of_source(base: &Path, source: &str) -> Option<String> {
    let rest = source.strip_prefix("avfs:")?;
    let tag = home_tag(base);
    if let Some(name) = rest.strip_suffix(&format!("@{tag}")) {
        return Some(name.to_string());
    }
    // Tagged with another home.
    if rest
        .rsplit_once('@')
        .is_some_and(|(_, t)| t.starts_with('/') || is_hash_tag(t))
    {
        return None;
    }
    Some(rest.to_string())
}

fn is_hash_tag(t: &str) -> bool {
    t.len() == 17 && t.starts_with('h') && t[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Default pidfile path of a mount point in the avfs home `base`.
pub fn pidfile_path(base: &Path, mountpoint: &Path) -> PathBuf {
    let key: String = mountpoint
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    base.join("run").join(format!("{key}.json"))
}

/// avfs mounts in the mount table: (mount point, source).
#[cfg(target_os = "linux")]
pub fn avfs_mount_table() -> Vec<(PathBuf, String)> {
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    info.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            // After the optional fields: "- fstype source superopts".
            let dash = fields.iter().position(|f| *f == "-")?;
            if *fields.get(dash + 1)? != "fuse.avfs" {
                return None;
            }
            Some((
                PathBuf::from(unescape_mountinfo(fields.get(4)?)),
                unescape_mountinfo(fields.get(dash + 2)?),
            ))
        })
        .collect()
}

/// avfs mounts in the mount table (only Linux exposes one; elsewhere pidfiles are used).
#[cfg(not(target_os = "linux"))]
pub fn avfs_mount_table() -> Vec<(PathBuf, String)> {
    Vec::new()
}

/// Undo mountinfo's `\ooo` octal escapes of space, tab, newline and backslash.
pub fn unescape_mountinfo(s: &str) -> String {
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

/// Whether process `pid` is running (a zombie counts as gone).
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks for existence.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| {
                s.rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().next())
                    != Some("Z")
            })
            .unwrap_or(true)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Pid recorded in a pidfile, if its process is running.
fn live_pid(pidfile: &Path) -> Option<(u32, serde_json::Value)> {
    let text = std::fs::read_to_string(pidfile).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    process_alive(pid).then_some((pid, v))
}

/// Mounts of `vault` from the avfs home `base`: on Linux every matching mount-table entry
/// (live or stale); elsewhere, the pidfiles of running mount daemons.
pub fn vault_mounts(base: &Path, vault: &str) -> Vec<VaultMount> {
    let mut found: Vec<VaultMount> = Vec::new();
    for (mp, source) in avfs_mount_table() {
        if vault_of_source(base, &source).as_deref() == Some(vault)
            && !found.iter().any(|m| m.mountpoint == mp)
        {
            let pid = live_pid(&pidfile_path(base, &mp)).map(|(p, _)| p);
            found.push(VaultMount {
                mountpoint: mp,
                pid,
            });
        }
    }
    if cfg!(target_os = "linux") {
        return found;
    }
    if let Ok(dir) = std::fs::read_dir(base.join("run")) {
        for entry in dir.flatten() {
            let Some((pid, v)) = live_pid(&entry.path()) else {
                continue;
            };
            if v["vault"].as_str() != Some(vault) {
                continue;
            }
            let Some(mp) = v["mountpoint"].as_str().map(PathBuf::from) else {
                continue;
            };
            if !found.iter().any(|m| m.mountpoint == mp) {
                found.push(VaultMount {
                    mountpoint: mp,
                    pid: Some(pid),
                });
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_scoped_to_their_home() {
        let a = Path::new("/nonexistent/a/.avfs");
        let b = Path::new("/nonexistent/b/.avfs");
        let src = mount_source(a, "v");
        assert_eq!(src, "avfs:v@/nonexistent/a/.avfs");
        assert_eq!(vault_of_source(a, &src).as_deref(), Some("v"));
        assert_eq!(vault_of_source(b, &src), None);
        // Legacy sources without a home match every home.
        assert_eq!(vault_of_source(b, "avfs:v").as_deref(), Some("v"));
        // A vault name containing '@' still round-trips.
        let src = mount_source(a, "me@work");
        assert_eq!(vault_of_source(a, &src).as_deref(), Some("me@work"));
        assert_eq!(vault_of_source(b, &src), None);
        // Unsafe characters are hashed.
        let odd = Path::new("/nonexistent/my home,x/.avfs");
        let tag = home_tag(odd);
        assert!(is_hash_tag(&tag), "{tag}");
        let src = mount_source(odd, "v");
        assert_eq!(vault_of_source(odd, &src).as_deref(), Some("v"));
        assert_eq!(vault_of_source(a, &src), None);
    }

    #[test]
    fn unescapes_mountinfo() {
        assert_eq!(unescape_mountinfo("/a\\040b"), "/a b");
    }
}

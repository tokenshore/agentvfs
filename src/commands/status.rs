//! status command - report whether a mount point is live, stale or not mounted.

use std::path::Path;

use clap::Args;
use serde::Serialize;

use crate::commands::mount::{default_pidfile, MountRecord};
use crate::commands::unmount::process_alive;
use crate::commands::Output;
use crate::error::Result;
use crate::mount::util::resolve_mountpoint;
use crate::vault::Config;

#[derive(Args)]
pub struct StatusArgs {
    /// Mount point to check
    pub mountpoint: String,
}

/// State of a mount point.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MountState {
    /// Mounted and answering requests.
    Live,
    /// Listed as mounted, but requests fail (the daemon died: ENOTCONN). Clean up with
    /// `avfs unmount --lazy`.
    Stale,
    /// Not a mount point.
    NotMounted,
}

#[derive(Serialize)]
struct StatusOutput {
    mountpoint: String,
    state: MountState,
    /// Filesystem type from the mount table (`fuse.avfs` for avfs mounts).
    fs_type: Option<String>,
    /// Mount source (`avfs:<vault>` for avfs mounts).
    source: Option<String>,
    /// Vault named in the mount's pidfile.
    vault: Option<String>,
    /// Daemon pid from the mount's pidfile.
    pid: Option<u32>,
    /// Whether that daemon process is running.
    daemon_alive: bool,
    /// Error of the failed `stat`/`statfs` of a stale mount.
    error: Option<String>,
}

/// Ask the filesystem itself: `stat` may be answered from the kernel's attribute cache after
/// the daemon died, `statfs` always reaches it (ENOTCONN once the connection is gone).
pub(crate) fn probe(mp: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::fs::metadata(mp)?;
    let path = std::ffi::CString::new(mp.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and an out-pointer to a zeroed statvfs.
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn run(args: StatusArgs, output: &Output) -> Result<()> {
    let mp = resolve_mountpoint(Path::new(&args.mountpoint));
    let config = Config::new()?;
    let record: Option<MountRecord> = std::fs::read_to_string(default_pidfile(&config, &mp))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    #[cfg(target_os = "linux")]
    let info = crate::mount::util::mount_info(&mp);
    #[cfg(not(target_os = "linux"))]
    let info = crate::mount::util::is_mountpoint(&mp).then(|| (String::new(), String::new()));
    let (state, error) = match &info {
        None => (MountState::NotMounted, None),
        Some(_) => match probe(&mp) {
            Ok(()) => (MountState::Live, None),
            Err(e) => (MountState::Stale, Some(e.to_string())),
        },
    };
    let pid = record.as_ref().map(|r| r.pid);
    let daemon_alive = pid.is_some_and(process_alive);
    let out = StatusOutput {
        mountpoint: mp.display().to_string(),
        state,
        fs_type: info.as_ref().map(|i| i.0.clone()).filter(|s| !s.is_empty()),
        source: info.as_ref().map(|i| i.1.clone()).filter(|s| !s.is_empty()),
        vault: record.map(|r| r.vault),
        pid,
        daemon_alive,
        error,
    };
    if output.is_json() {
        output.print_json(&out);
    } else {
        let state = match out.state {
            MountState::Live => "live",
            MountState::Stale => "stale",
            MountState::NotMounted => "not mounted",
        };
        print!("{}: {state}", out.mountpoint);
        if let Some(v) = &out.vault {
            print!(" (vault {v}");
            if let Some(pid) = out.pid {
                print!(
                    ", pid {pid}{}",
                    if out.daemon_alive {
                        ""
                    } else {
                        ", not running"
                    }
                );
            }
            print!(")");
        }
        println!();
    }
    Ok(())
}

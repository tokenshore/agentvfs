//! unmount command - unmount a FUSE filesystem and wait for its daemon to exit.

use std::path::Path;
use std::time::{Duration, Instant};

use clap::Args;
use serde::Serialize;

use crate::commands::mount::{default_pidfile, MountRecord};
use crate::commands::Output;
use crate::error::{Result, VfsError};
use crate::mount::util::{is_mountpoint, resolve_mountpoint, unmount_path};
use crate::vault::Config;

#[derive(Args)]
pub struct UnmountArgs {
    /// Mount point to unmount
    pub mountpoint: String,

    /// Lazy unmount (detach now, cleanup later)
    #[arg(short, long)]
    pub lazy: bool,

    /// Seconds to wait for the mount daemon to save pending writes and exit
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
}

#[derive(Serialize)]
struct UnmountOutput {
    mountpoint: String,
    success: bool,
    daemon_pid: Option<u32>,
}

pub fn run(args: UnmountArgs, output: &Output) -> Result<()> {
    let mp = Path::new(&args.mountpoint);
    let canon = resolve_mountpoint(mp);
    let config = Config::new()?;
    let pidfile = default_pidfile(&config, &canon);
    let record: Option<MountRecord> = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    if is_mountpoint(&canon) {
        unmount_path(&canon, args.lazy).map_err(|e| {
            VfsError::Internal(format!("{e} (files still open? close them or use --lazy)"))
        })?;
    } else if record.is_none() {
        return Err(VfsError::InvalidInput(format!(
            "{} is not mounted",
            canon.display()
        )));
    }

    // The daemon saves pending writes and exits once the kernel ends the session.
    let pid = record.as_ref().map(|r| r.pid);
    if let Some(pid) = pid {
        let deadline = Instant::now() + Duration::from_secs(args.timeout);
        while process_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if process_alive(pid) && !args.lazy {
            return Err(VfsError::Internal(format!(
                "mount daemon {pid} did not exit within {}s",
                args.timeout
            )));
        }
        let _ = std::fs::remove_file(&pidfile);
    }

    if output.is_json() {
        output.print_json(&UnmountOutput {
            mountpoint: canon.display().to_string(),
            success: true,
            daemon_pid: pid,
        });
    } else {
        println!("Unmounted {}", canon.display());
    }

    Ok(())
}

/// Whether process `pid` exists and is not a zombie.
pub(crate) fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return false;
    }
    // A zombie (exited, not yet reaped) counts as gone.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            s.rsplit(')')
                .next()
                .and_then(|rest| rest.split_whitespace().next())
                != Some("Z")
        })
        .unwrap_or(true)
}

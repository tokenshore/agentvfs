//! POSIX behaviour of a real FUSE mount.
//!
//! These tests mount vaults with `avfs mount` (daemon mode) and drive the mount with ordinary
//! system calls. They need `/dev/fuse` and `fusermount3` (or `fusermount`); without them each
//! test prints a note and passes.

#![cfg(all(all(feature = "fuse", unix), target_os = "linux"))]

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;

fn avfs_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_avfs"))
}

fn fuse_available() -> bool {
    if !Path::new("/dev/fuse").exists() {
        return false;
    }
    ["fusermount3", "fusermount"].iter().any(|b| {
        Command::new(b)
            .arg("--version")
            .output()
            .map(|o| o.status.success() || !o.stderr.is_empty())
            .unwrap_or(false)
    })
}

macro_rules! require_fuse {
    () => {
        if !fuse_available() {
            eprintln!("skipping: /dev/fuse or fusermount3 not available");
            return;
        }
    };
}

/// An isolated avfs home with helpers to run the CLI.
struct Env {
    home: TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self) -> &Path {
        self.home.path()
    }

    fn avfs(&self, args: &[&str]) -> String {
        let out = Command::new(avfs_bin())
            .env("HOME", self.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "avfs {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Run avfs expecting failure; returns stderr.
    fn avfs_fails(&self, args: &[&str]) -> String {
        let out = Command::new(avfs_bin())
            .env("HOME", self.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "avfs {:?} unexpectedly succeeded: {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn vault(&self, name: &str) {
        self.avfs(&["vault", "create", "--shared-blob", name]);
    }

    fn mount(&self, vault: &str, extra: &[&str]) -> Mount {
        self.mount_at(vault, &format!("mnt-{vault}"), extra)
    }

    fn mount_at(&self, vault: &str, dir: &str, extra: &[&str]) -> Mount {
        let dir = self.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        let mut args = vec!["mount"];
        args.extend_from_slice(extra);
        args.push(vault);
        let d = dir.to_str().unwrap().to_string();
        args.push(&d);
        self.avfs(&args);
        Mount {
            home: self.path().to_path_buf(),
            dir,
            mounted: true,
        }
    }
}

struct Mount {
    home: PathBuf,
    dir: PathBuf,
    mounted: bool,
}

impl Mount {
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn unmount(&mut self) {
        if !self.mounted {
            return;
        }
        let out = Command::new(avfs_bin())
            .env("HOME", &self.home)
            .args(["unmount", self.dir.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "unmount failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.mounted = false;
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new(avfs_bin())
                .env("HOME", &self.home)
                .args(["unmount", self.dir.to_str().unwrap()])
                .output();
            let _ = Command::new("fusermount3")
                .args(["-uz", self.dir.to_str().unwrap()])
                .output();
        }
    }
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[test]
fn symlinks_hardlinks_modes_and_times() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);

    // symlink + readlink
    fs::write(m.p("target.txt"), b"hello").unwrap();
    std::os::unix::fs::symlink("target.txt", m.p("link")).unwrap();
    assert_eq!(fs::read_link(m.p("link")).unwrap(), Path::new("target.txt"));
    assert_eq!(fs::read(m.p("link")).unwrap(), b"hello");
    assert!(fs::symlink_metadata(m.p("link"))
        .unwrap()
        .file_type()
        .is_symlink());
    std::os::unix::fs::symlink("missing", m.p("dangling")).unwrap();
    assert!(fs::metadata(m.p("dangling")).is_err());

    // hard links share content and count names
    fs::hard_link(m.p("target.txt"), m.p("hard.txt")).unwrap();
    assert_eq!(fs::metadata(m.p("target.txt")).unwrap().nlink(), 2);
    assert_eq!(
        fs::metadata(m.p("target.txt")).unwrap().ino(),
        fs::metadata(m.p("hard.txt")).unwrap().ino()
    );
    fs::write(m.p("hard.txt"), b"changed").unwrap();
    assert_eq!(fs::read(m.p("target.txt")).unwrap(), b"changed");
    fs::remove_file(m.p("target.txt")).unwrap();
    assert_eq!(fs::read(m.p("hard.txt")).unwrap(), b"changed");
    assert_eq!(fs::metadata(m.p("hard.txt")).unwrap().nlink(), 1);

    // chmod + exec
    fs::write(m.p("run.sh"), b"#!/bin/sh\necho ran\n").unwrap();
    fs::set_permissions(m.p("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fs::metadata(m.p("run.sh")).unwrap().mode() & 0o777, 0o755);
    let out = Command::new(m.p("run.sh")).output().unwrap();
    assert_eq!(out.stdout, b"ran\n");
    fs::set_permissions(m.p("run.sh"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::metadata(m.p("run.sh")).unwrap().mode() & 0o777, 0o600);

    // create honours the mode (and umask)
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o640)
        .open(m.p("private"))
        .unwrap();
    drop(f);
    assert_eq!(
        fs::metadata(m.p("private")).unwrap().mode() & 0o777,
        0o640 & !umask()
    );

    // mode 0 is a real mode, not "unset"
    drop(
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o000)
            .open(m.p("no-access"))
            .unwrap(),
    );
    assert_eq!(fs::metadata(m.p("no-access")).unwrap().mode() & 0o7777, 0);

    // uid/gid default to the mounting user
    let md = fs::metadata(m.p("private")).unwrap();
    assert_eq!(md.uid(), unsafe { libc::getuid() });
    assert_eq!(md.gid(), unsafe { libc::getgid() });

    // utimensat with nanoseconds
    let times = [
        libc::timespec {
            tv_sec: 1_600_000_000,
            tv_nsec: 123_456_789,
        },
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 987_654_321,
        },
    ];
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            cstr(&m.p("run.sh")).as_ptr(),
            times.as_ptr(),
            0,
        )
    };
    assert_eq!(rc, 0, "utimensat errno {}", errno());
    let md = fs::metadata(m.p("run.sh")).unwrap();
    assert_eq!((md.mtime(), md.mtime_nsec()), (1_700_000_000, 987_654_321));

    // writes move mtime and ctime forward
    let before = fs::metadata(m.p("hard.txt")).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(m.p("hard.txt"), b"again").unwrap();
    let after = fs::metadata(m.p("hard.txt")).unwrap();
    assert!(after.modified().unwrap() > before.modified().unwrap());
    assert!((after.ctime(), after.ctime_nsec()) > (before.ctime(), before.ctime_nsec()));

    // everything survives a remount
    let mut m = m;
    m.unmount();
    let m = env.mount("v", &[]);
    assert_eq!(fs::read_link(m.p("link")).unwrap(), Path::new("target.txt"));
    assert_eq!(fs::metadata(m.p("run.sh")).unwrap().mode() & 0o777, 0o600);
    let md = fs::metadata(m.p("run.sh")).unwrap();
    assert_eq!((md.mtime(), md.mtime_nsec()), (1_700_000_000, 987_654_321));
    assert_eq!(fs::read(m.p("hard.txt")).unwrap(), b"again");
}

fn umask() -> u32 {
    unsafe {
        let old = libc::umask(0o022);
        libc::umask(old);
        old as u32
    }
}

#[test]
fn rename_variants() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);

    // rename over an existing file (git's lockfile protocol)
    fs::write(m.p("index"), b"old").unwrap();
    fs::write(m.p("index.lock"), b"new").unwrap();
    fs::rename(m.p("index.lock"), m.p("index")).unwrap();
    assert_eq!(fs::read(m.p("index")).unwrap(), b"new");
    assert!(!m.p("index.lock").exists());

    // rename a directory into another directory, contents follow
    fs::create_dir_all(m.p("a/b")).unwrap();
    fs::write(m.p("a/b/f"), b"x").unwrap();
    fs::create_dir(m.p("dst")).unwrap();
    fs::rename(m.p("a"), m.p("dst/a")).unwrap();
    assert_eq!(fs::read(m.p("dst/a/b/f")).unwrap(), b"x");
    assert!(!m.p("a").exists());

    // directory over an empty directory replaces it; over a non-empty one fails
    fs::create_dir(m.p("empty")).unwrap();
    fs::rename(m.p("dst/a"), m.p("empty")).unwrap();
    assert_eq!(fs::read(m.p("empty/b/f")).unwrap(), b"x");
    fs::create_dir_all(m.p("full/inner")).unwrap();
    fs::create_dir(m.p("other")).unwrap();
    let err = fs::rename(m.p("other"), m.p("full")).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTEMPTY));

    // file over directory / directory over file
    fs::write(m.p("file"), b"f").unwrap();
    assert_eq!(
        fs::rename(m.p("file"), m.p("other"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EISDIR)
    );
    assert_eq!(
        fs::rename(m.p("other"), m.p("file"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTDIR)
    );

    // a directory cannot move into itself
    assert_eq!(
        fs::rename(m.p("empty"), m.p("empty/b/inside"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );

    // RENAME_NOREPLACE
    fs::write(m.p("keep"), b"keep").unwrap();
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            cstr(&m.p("file")).as_ptr(),
            libc::AT_FDCWD,
            cstr(&m.p("keep")).as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    assert_eq!((rc, errno()), (-1, libc::EEXIST));
    assert_eq!(fs::read(m.p("keep")).unwrap(), b"keep");

    // renaming a file that is open keeps the handle working
    let mut f = File::create(m.p("open")).unwrap();
    f.write_all(b"before ").unwrap();
    fs::rename(m.p("open"), m.p("moved")).unwrap();
    f.write_all(b"after").unwrap();
    drop(f);
    assert_eq!(fs::read(m.p("moved")).unwrap(), b"before after");

    // hard link + rename of one name onto the other is a no-op
    fs::hard_link(m.p("moved"), m.p("moved2")).unwrap();
    fs::rename(m.p("moved"), m.p("moved2")).unwrap();
    assert!(m.p("moved").exists() && m.p("moved2").exists());
}

#[test]
fn truncate_mmap_append_and_unlinked_open_files() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);

    // ftruncate then write through a shared mapping, as linkers do
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(m.p("out.bin"))
        .unwrap();
    f.set_len(8192).unwrap();
    assert_eq!(f.metadata().unwrap().len(), 8192);
    assert_eq!(fs::metadata(m.p("out.bin")).unwrap().len(), 8192);
    unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            8192,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            f.as_raw_fd(),
            0,
        );
        assert_ne!(p, libc::MAP_FAILED, "mmap errno {}", errno());
        std::ptr::copy_nonoverlapping(b"hello".as_ptr(), p as *mut u8, 5);
        *(p as *mut u8).add(8191) = b'!';
        assert_eq!(libc::msync(p, 8192, libc::MS_SYNC), 0);
        libc::munmap(p, 8192);
    }
    drop(f);
    let data = fs::read(m.p("out.bin")).unwrap();
    assert_eq!(data.len(), 8192);
    assert_eq!(&data[..5], b"hello");
    assert_eq!(data[8191], b'!');

    // truncate down and up
    let f = OpenOptions::new().write(true).open(m.p("out.bin")).unwrap();
    f.set_len(3).unwrap();
    drop(f);
    assert_eq!(fs::read(m.p("out.bin")).unwrap(), b"hel");
    let rc = unsafe { libc::truncate(cstr(&m.p("out.bin")).as_ptr(), 6) };
    assert_eq!(rc, 0);
    assert_eq!(fs::read(m.p("out.bin")).unwrap(), b"hel\0\0\0");

    // O_APPEND
    fs::write(m.p("log"), b"a\n").unwrap();
    let mut f = OpenOptions::new().append(true).open(m.p("log")).unwrap();
    f.write_all(b"b\n").unwrap();
    drop(f);
    assert_eq!(fs::read(m.p("log")).unwrap(), b"a\nb\n");

    // a file stays readable and writable through open handles after unlink
    fs::write(m.p("tmp"), b"still here").unwrap();
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(m.p("tmp"))
        .unwrap();
    fs::remove_file(m.p("tmp")).unwrap();
    assert!(!m.p("tmp").exists());
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    assert_eq!(s, "still here");
    f.seek(SeekFrom::Start(0)).unwrap();
    f.write_all(b"STILL").unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    s.clear();
    f.read_to_string(&mut s).unwrap();
    assert_eq!(s, "STILL here");
    drop(f);

    // sizes of files being written are visible to other opens before close
    let mut w = File::create(m.p("growing")).unwrap();
    w.write_all(&[7u8; 10_000]).unwrap();
    let r = File::open(m.p("growing")).unwrap();
    assert_eq!(r.metadata().unwrap().len(), 10_000);
    drop(w);

    // fsync, fdatasync
    let f = File::create(m.p("synced")).unwrap();
    f.sync_all().unwrap();
    f.sync_data().unwrap();
}

#[test]
fn large_file_sequential_io() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let mut m = env.mount("v", &[]);
    const MB: usize = 1 << 20;
    let size = 64 * MB;
    let chunk: Vec<u8> = (0..MB).map(|i| (i * 31 % 251) as u8).collect();

    let t = Instant::now();
    let mut f = File::create(m.p("big")).unwrap();
    for _ in 0..size / MB {
        f.write_all(&chunk).unwrap();
    }
    f.sync_all().unwrap();
    drop(f);
    let write = t.elapsed();
    m.unmount();

    // read through a fresh mount (cold kernel page cache for this file)
    let m = env.mount("v", &[]);
    let t = Instant::now();
    let mut f = File::open(m.p("big")).unwrap();
    let mut buf = vec![0u8; MB];
    let mut total = 0;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        assert_eq!(buf[..n], chunk[total % MB..total % MB + n]);
        total += n;
    }
    let read = t.elapsed();
    assert_eq!(total, size);
    let mbps = |d: Duration| size as f64 / MB as f64 / d.as_secs_f64();
    eprintln!(
        "64 MiB sequential: write {:.0} MiB/s, cold read {:.0} MiB/s",
        mbps(write),
        mbps(read)
    );

    // random access in the middle
    let mut f = File::open(m.p("big")).unwrap();
    f.seek(SeekFrom::Start((32 * MB + 5) as u64)).unwrap();
    let mut b = [0u8; 4];
    f.read_exact(&mut b).unwrap();
    assert_eq!(&b, &chunk[5..9]);
}

#[test]
fn git_works_inside_the_mount() {
    require_fuse!();
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipping: git not installed");
        return;
    }
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&m.dir)
            .env("HOME", env.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q"]);
    fs::write(m.p("a.txt"), b"one\n").unwrap();
    fs::write(m.p("tool.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(m.p("tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a.txt", m.p("alias")).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "first"]);
    assert_eq!(git(&["status", "--porcelain"]), "");
    let tree = git(&["ls-tree", "HEAD"]);
    assert!(
        tree.contains("100755 blob") && tree.contains("tool.sh"),
        "{tree}"
    );
    assert!(
        tree.contains("120000 blob") && tree.contains("alias"),
        "{tree}"
    );
    fs::write(m.p("a.txt"), b"two\n").unwrap();
    assert!(git(&["diff"]).contains("+two"));
    git(&["checkout", "-qb", "feature"]);
    git(&["commit", "-qam", "second"]);
    git(&["checkout", "-q", "main"]);
    assert_eq!(fs::read(m.p("a.txt")).unwrap(), b"one\n");
    git(&["merge", "-q", "feature"]);
    git(&["gc", "-q"]);
    assert_eq!(git(&["log", "--format=%s"]).trim(), "second\nfirst");
    assert_eq!(git(&["fsck", "--no-progress"]).trim(), "");
}

#[test]
fn import_fork_and_concurrent_mounts() {
    require_fuse!();
    let env = Env::new();
    // a source tree with modes, nanosecond mtimes, a symlink and a hard link
    let src = env.path().join("src");
    fs::create_dir_all(src.join("bin")).unwrap();
    fs::create_dir_all(src.join("target/debug")).unwrap();
    fs::write(src.join("bin/tool"), b"#!/bin/sh\necho tool\n").unwrap();
    fs::set_permissions(src.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(src.join("data"), b"shared").unwrap();
    fs::hard_link(src.join("data"), src.join("data2")).unwrap();
    std::os::unix::fs::symlink("bin/tool", src.join("tool")).unwrap();
    fs::write(src.join("target/debug/junk"), b"junk").unwrap();
    let times = [
        libc::timespec {
            tv_sec: 1_650_000_000,
            tv_nsec: 111_222_333,
        },
        libc::timespec {
            tv_sec: 1_650_000_000,
            tv_nsec: 444_555_666,
        },
    ];
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            cstr(&src.join("bin/tool")).as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        );
    }
    env.vault("base");
    env.avfs(&[
        "--vault",
        "base",
        "import",
        "-r",
        "--exclude",
        "target",
        src.to_str().unwrap(),
        "/",
    ]);

    let n = 3;
    let mut mounts = Vec::new();
    for i in 0..n {
        let name = format!("agent{i}");
        env.avfs(&["vault", "fork", "base", &name]);
        mounts.push(env.mount(&name, &[]));
    }
    let m0 = &mounts[0];
    assert!(!m0.p("target").exists());
    let md = fs::metadata(m0.p("bin/tool")).unwrap();
    assert_eq!(md.mode() & 0o777, 0o755);
    assert_eq!((md.mtime(), md.mtime_nsec()), (1_650_000_000, 444_555_666));
    assert_eq!(fs::read_link(m0.p("tool")).unwrap(), Path::new("bin/tool"));
    assert_eq!(fs::metadata(m0.p("data")).unwrap().nlink(), 2);
    assert_eq!(
        Command::new(m0.p("tool")).output().unwrap().stdout,
        b"tool\n"
    );

    // every agent writes at once; nothing leaks between forks
    std::thread::scope(|s| {
        for (i, m) in mounts.iter().enumerate() {
            s.spawn(move || {
                fs::create_dir(m.p("work")).unwrap();
                for j in 0..300 {
                    fs::write(m.p(&format!("work/f{j}")), format!("agent{i} file{j}")).unwrap();
                }
                fs::write(m.p("data"), format!("agent{i}")).unwrap();
            });
        }
    });
    for (i, m) in mounts.iter().enumerate() {
        assert_eq!(fs::read_dir(m.p("work")).unwrap().count(), 300);
        assert_eq!(
            fs::read_to_string(m.p("work/f299")).unwrap(),
            format!("agent{i} file299")
        );
        assert_eq!(
            fs::read_to_string(m.p("data2")).unwrap(),
            format!("agent{i}")
        );
    }
    drop(mounts);

    // the base is untouched
    let out = env.avfs(&["--vault", "base", "cat", "/data"]);
    assert_eq!(out, "shared");
}

#[test]
fn daemon_exits_when_unmounted_externally() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let mut m = env.mount("v", &[]);
    let run = env.path().join(".avfs/run");
    let record = fs::read_dir(&run)
        .unwrap()
        .next()
        .expect("pidfile")
        .unwrap()
        .path();
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let pid = json["pid"].as_i64().expect("pid") as i32;
    assert!(unsafe { libc::kill(pid, 0) } == 0);
    // Retry briefly: a desktop indexer may glance at a fresh mount and make it busy.
    let mut out = None;
    for _ in 0..20 {
        let o = Command::new("fusermount3")
            .args(["-u", m.dir.to_str().unwrap()])
            .output()
            .or_else(|_| {
                Command::new("fusermount")
                    .args(["-u", m.dir.to_str().unwrap()])
                    .output()
            })
            .unwrap();
        let busy = String::from_utf8_lossy(&o.stderr).contains("busy");
        out = Some(o);
        if !busy {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let out = out.unwrap();
    assert!(
        out.status.success(),
        "fusermount -u: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    m.mounted = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let gone = unsafe { libc::kill(pid, 0) } != 0
            || fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|s| s.contains(") Z "))
                .unwrap_or(true);
        if gone {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let log = fs::read_to_string(env.path().join(".avfs/logs/mount-v.log")).unwrap_or_default();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    panic!("avfs mount daemon {pid} still running after fusermount3 -u: {stat}\n{log}");
}

#[test]
fn proxy_timeout_returns_output_and_checkpoint() {
    require_fuse!();

    for (script, exit_code) in [
        ("echo started; echo warning >&2; sleep 5; echo finished", -1),
        (
            "trap 'exit 0' TERM; echo started; echo warning >&2; sleep 5; echo finished",
            0,
        ),
    ] {
        for json in [false, true] {
            let env = Env::new();
            env.vault("v");
            let mut cmd = Command::new(avfs_bin());
            cmd.env("HOME", env.path());
            if json {
                cmd.arg("--json");
            }
            let out = cmd
                .args([
                    "--vault",
                    "v",
                    "proxy",
                    "exec",
                    "--timeout",
                    "300",
                    "--",
                    "sh",
                    "-c",
                    script,
                ])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1));
            if json {
                let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(value["kind"], "proxy_exec_result");
                assert_eq!(value["success"], false);
                assert_eq!(value["result"]["timed_out"], true);
                assert_eq!(value["result"]["exit_code"], exit_code);
                assert_eq!(value["result"]["stdout"], "started\n");
                assert!(value["result"]["stderr"]
                    .as_str()
                    .unwrap()
                    .contains("warning"));
                assert!(!value["result"]["checkpoint"].as_str().unwrap().is_empty());
            } else {
                assert_eq!(out.stdout, b"started\n");
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(stderr.contains("warning"));
                assert!(stderr.contains("(timed out)"));
            }
        }
    }
}

#[test]
fn checkpoint_restore_while_mounted() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);
    fs::write(m.p("notes.md"), b"good").unwrap();
    // let the mount's group commit land before another process reads the vault
    std::thread::sleep(Duration::from_millis(100));
    env.avfs(&["--vault", "v", "checkpoint", "save", "before-risky-change"]);
    fs::write(m.p("notes.md"), b"broken").unwrap();
    fs::write(m.p("extra"), b"x").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    env.avfs(&[
        "--vault",
        "v",
        "checkpoint",
        "restore",
        "before-risky-change",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ok = fs::read(m.p("notes.md")).ok().as_deref() == Some(&b"good"[..])
            && !m.p("extra").exists();
        if ok {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mount did not pick up the restored checkpoint"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn scratch_dirs_live_outside_the_vault() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let mut m = env.mount(
        "v",
        &["--scratch", "target", "--scratch", "node_modules/.cache"],
    );
    assert!(fs::symlink_metadata(m.p("target"))
        .unwrap()
        .file_type()
        .is_symlink());
    fs::create_dir_all(m.p("target/debug")).unwrap();
    fs::write(m.p("target/debug/out"), b"build output").unwrap();
    fs::write(m.p("node_modules/.cache/x"), b"cache").unwrap();
    let scratch = env.path().join(".avfs/scratch/v/target/debug/out");
    assert_eq!(fs::read(&scratch).unwrap(), b"build output");
    m.unmount();
    // deleting the vault removes its scratch area
    env.avfs(&["vault", "delete", "-y", "v"]);
    assert!(!env.path().join(".avfs/scratch/v").exists());
}

#[test]
fn readonly_mount_rejects_writes() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    env.avfs(&["--vault", "v", "write", "/f", "data"]);
    let m = env.mount("v", &["--readonly"]);
    assert_eq!(fs::read(m.p("f")).unwrap(), b"data");
    let err = fs::write(m.p("g"), b"x").unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS));
}

#[test]
fn fifos_and_sockets() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);
    let fifo = m.p("pipe");
    assert_eq!(unsafe { libc::mkfifo(cstr(&fifo).as_ptr(), 0o640) }, 0);
    let md = fs::symlink_metadata(&fifo).unwrap();
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&md.file_type()));
    assert_eq!(md.mode() & 0o777, 0o640 & !umask());
    fs::set_permissions(&fifo, fs::Permissions::from_mode(0o600)).unwrap();
    let md = fs::symlink_metadata(&fifo).unwrap();
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&md.file_type()));
    assert_eq!(md.mode() & 0o777, 0o600);
    // data flows through the kernel pipe
    let writer = {
        let fifo = fifo.clone();
        std::thread::spawn(move || fs::write(fifo, b"through the pipe").unwrap())
    };
    assert_eq!(fs::read(&fifo).unwrap(), b"through the pipe");
    writer.join().unwrap();

    let sock = m.p("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let md = fs::symlink_metadata(&sock).unwrap();
    assert!(std::os::unix::fs::FileTypeExt::is_socket(&md.file_type()));
    let mut c = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let (mut s, _) = listener.accept().unwrap();
    c.write_all(b"ping").unwrap();
    let mut b = [0u8; 4];
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"ping");
    fs::remove_file(&sock).unwrap();
    fs::remove_file(&fifo).unwrap();
}

/// Many threads creating, writing, renaming and unlinking in the same directories at once,
/// on a single-threaded and a multi-threaded mount. Every surviving file must hold exactly
/// what was last written to it, through the mount, after a remount, and in the vault.
fn concurrent_namespace_stress(threads_flag: &[&str]) {
    let env = Env::new();
    env.vault("v");
    let mut m = env.mount("v", threads_flag);
    const WORKERS: usize = 8;
    const ROUNDS: usize = 150;
    for d in 0..4 {
        fs::create_dir(m.p(&format!("d{d}"))).unwrap();
    }
    let root = m.dir.clone();
    let handles: Vec<_> = (0..WORKERS)
        .map(|w| {
            let root = root.clone();
            std::thread::spawn(move || {
                for r in 0..ROUNDS {
                    let dir = root.join(format!("d{}", r % 4));
                    let tmp = dir.join(format!(".tmp-{w}-{r}"));
                    let body = format!("worker {w} round {r}\n").repeat(1 + r % 7);
                    fs::write(&tmp, &body).unwrap();
                    // Atomic replace of a name other workers also replace.
                    let shared = dir.join(format!("shared-{}", r % 5));
                    fs::rename(&tmp, &shared).unwrap();
                    // A private file that survives, renamed across directories.
                    let own = root
                        .join(format!("d{}", (r + 1) % 4))
                        .join(format!("own-{w}-{r}"));
                    fs::write(dir.join(format!("p-{w}-{r}")), &body).unwrap();
                    fs::rename(dir.join(format!("p-{w}-{r}")), &own).unwrap();
                    // A file that comes and goes.
                    let gone = dir.join(format!("gone-{w}"));
                    fs::write(&gone, b"x").unwrap();
                    fs::remove_file(&gone).unwrap();
                    // Lookups racing all of the above.
                    let _ = fs::read_dir(&dir).unwrap().count();
                    let _ = fs::metadata(&shared);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let check = |root: &Path| {
        let mut own = 0;
        for d in 0..4 {
            for e in fs::read_dir(root.join(format!("d{d}"))).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                let data = fs::read_to_string(e.path()).unwrap();
                assert!(
                    !name.starts_with(".tmp-") && !name.starts_with("gone-"),
                    "{name}"
                );
                if let Some(rest) = name.strip_prefix("own-") {
                    let (w, r) = rest.split_once('-').unwrap();
                    let r: usize = r.parse().unwrap();
                    assert_eq!(data, format!("worker {w} round {r}\n").repeat(1 + r % 7));
                    assert_eq!(e.metadata().unwrap().len() as usize, data.len());
                    own += 1;
                } else {
                    assert!(name.starts_with("shared-"), "{name}");
                    // Whole content of one writer, never a mix.
                    let first = data.lines().next().unwrap().to_string();
                    assert!(data.lines().all(|l| l == first), "{name}: {data:?}");
                }
            }
        }
        assert_eq!(own, WORKERS * ROUNDS);
    };
    check(&m.dir);
    m.unmount();
    let m2 = env.mount("v", threads_flag);
    check(&m2.dir);
    let listing = env.avfs(&["--vault", "v", "ls", "/d0"]);
    assert!(listing.contains("own-"), "{listing}");
}

#[test]
fn concurrent_creates_renames_and_unlinks() {
    require_fuse!();
    concurrent_namespace_stress(&[]);
}

#[test]
fn concurrent_creates_renames_and_unlinks_multithreaded() {
    require_fuse!();
    concurrent_namespace_stress(&["--threads", "4"]);
}

/// git in several worktree-like checkouts of one mount at once, plus a writer hammering the
/// same mount: every repository must stay consistent (`git fsck`).
#[test]
fn git_under_parallel_load() {
    require_fuse!();
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipping: git not installed");
        return;
    }
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &["--threads", "4"]);
    let home = env.path().to_path_buf();
    let git = move |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let noise = {
        let (dir, stop) = (m.p("noise"), stop.clone());
        fs::create_dir(&dir).unwrap();
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let p = dir.join(format!("n{}", i % 50));
                fs::write(&p, i.to_string().repeat(100)).unwrap();
                if i.is_multiple_of(3) {
                    let _ = fs::remove_file(&p);
                }
                i += 1;
            }
        })
    };
    let repos: Vec<_> = (0..4)
        .map(|r| {
            let dir = m.p(&format!("repo{r}"));
            let git = git.clone();
            std::thread::spawn(move || {
                fs::create_dir(&dir).unwrap();
                git(&dir, &["init", "-q"]);
                for c in 0..8 {
                    for f in 0..10 {
                        let sub = dir.join(format!("src{}", f % 3));
                        fs::create_dir_all(&sub).unwrap();
                        fs::write(sub.join(format!("f{f}.txt")), format!("{r} {c} {f}\n")).unwrap();
                    }
                    git(&dir, &["add", "-A"]);
                    git(&dir, &["commit", "-qm", &format!("c{c}")]);
                }
                git(&dir, &["gc", "-q"]);
                assert_eq!(git(&dir, &["status", "--porcelain"]), "");
                assert_eq!(git(&dir, &["fsck", "--no-progress"]).trim(), "");
                assert_eq!(git(&dir, &["rev-list", "--count", "HEAD"]).trim(), "8");
            })
        })
        .collect();
    for r in repos {
        r.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    noise.join().unwrap();
}

/// `--scratch target --scratch-seed`: a warm `target/` imported into the vault is copied to the
/// fork's scratch directory (contents, modes, nanosecond mtimes, symlinks) and replaced in the
/// vault by the scratch link; the base vault keeps its copy.
#[test]
fn scratch_seed_copies_warm_target() {
    require_fuse!();
    let env = Env::new();
    let src = env.path().join("src");
    fs::create_dir_all(src.join("target/debug/deps")).unwrap();
    fs::write(src.join("Cargo.toml"), b"[package]\n").unwrap();
    fs::write(src.join("target/debug/app"), b"\x7fELF").unwrap();
    fs::set_permissions(
        src.join("target/debug/app"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(src.join("target/debug/deps/lib.rlib"), vec![7u8; 300_000]).unwrap();
    std::os::unix::fs::symlink("deps/lib.rlib", src.join("target/debug/link")).unwrap();
    let times = [
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 123_456_789,
        },
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 987_654_321,
        },
    ];
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            cstr(&src.join("target/debug/deps/lib.rlib")).as_ptr(),
            times.as_ptr(),
            0,
        );
    }
    env.vault("base");
    env.avfs(&[
        "--vault",
        "base",
        "import",
        "-r",
        src.to_str().unwrap(),
        "/",
    ]);
    env.avfs(&["vault", "fork", "base", "agent"]);

    // Without --scratch-seed an existing directory is refused.
    let dir = env.path().join("mnt-agent");
    fs::create_dir_all(&dir).unwrap();
    let out = Command::new(avfs_bin())
        .env("HOME", env.path())
        .args([
            "mount",
            "--scratch",
            "target",
            "agent",
            dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--scratch-seed"));

    let mut m = env.mount("agent", &["--scratch", "target", "--scratch-seed"]);
    assert!(fs::symlink_metadata(m.p("target"))
        .unwrap()
        .file_type()
        .is_symlink());
    let rlib = m.p("target/debug/deps/lib.rlib");
    assert_eq!(fs::read(&rlib).unwrap(), vec![7u8; 300_000]);
    let md = fs::metadata(&rlib).unwrap();
    assert_eq!((md.mtime(), md.mtime_nsec()), (1_700_000_000, 987_654_321));
    assert_eq!(
        fs::metadata(m.p("target/debug/app")).unwrap().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(m.p("target/debug/link")).unwrap(),
        PathBuf::from("deps/lib.rlib")
    );
    let scratch = env
        .path()
        .join(".avfs/scratch/agent/target/debug/deps/lib.rlib");
    assert!(scratch.exists());
    // Build output written now lands in scratch, and survives a remount without re-seeding.
    fs::write(m.p("target/debug/new"), b"fresh").unwrap();
    m.unmount();
    let m = env.mount("agent", &["--scratch", "target", "--scratch-seed"]);
    assert_eq!(fs::read(m.p("target/debug/new")).unwrap(), b"fresh");
    drop(m);
    // The base vault still holds its target/.
    let ls = env.avfs(&["--vault", "base", "ls", "/target/debug"]);
    assert!(ls.contains("app"), "{ls}");
}

/// `avfs status`: live while mounted, stale once the daemon is gone without unmounting, and
/// not-mounted afterwards.
#[test]
fn status_reports_live_stale_and_not_mounted() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let m = env.mount("v", &[]);
    let mp = m.dir.to_str().unwrap().to_string();
    let status = |env: &Env| -> serde_json::Value {
        serde_json::from_str(&env.avfs(&["--json", "status", &mp])).unwrap()
    };
    let live = status(&env);
    assert_eq!(live["state"], "live", "{live}");
    assert_eq!(live["vault"], "v");
    assert_eq!(live["fs_type"], "fuse.avfs");
    assert_eq!(live["daemon_alive"], true);
    let pid = live["pid"].as_u64().unwrap() as i32;

    unsafe { libc::kill(pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stale = status(&env);
    while stale["state"] != "stale" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        stale = status(&env);
    }
    assert_eq!(stale["state"], "stale", "{stale}");
    assert_eq!(stale["daemon_alive"], false);

    // Clean up the dead mount; the pidfile goes with it.
    env.avfs(&["unmount", "--lazy", &mp]);
    let gone = status(&env);
    assert_eq!(gone["state"], "not-mounted", "{gone}");
    std::mem::forget(m);
}

/// A failed mount over a live mount must not delete the live mount's pidfile, and `vault
/// delete` must refuse while the vault is mounted, pidfile or not.
#[test]
fn failed_duplicate_mount_keeps_the_live_mount() {
    require_fuse!();
    let env = Env::new();
    env.vault("t");
    let m = env.mount("t", &[]);
    fs::write(m.p("f"), b"data\n").unwrap();
    let mp = m.dir.to_str().unwrap().to_string();
    let status = || -> serde_json::Value {
        serde_json::from_str(&env.avfs(&["--json", "status", &mp])).unwrap()
    };
    let before = status();
    let pid = before["pid"].as_u64().expect("pid");

    // Mounting again over the live mount fails with a clear message ...
    let err = env.avfs_fails(&["mount", "t", &mp]);
    assert!(err.contains("already mounted"), "{err}");
    assert!(err.contains("vault t"), "{err}");
    assert!(err.contains(&format!("pid {pid}")), "{err}");
    assert!(err.contains("avfs unmount"), "{err}");
    assert!(!err.contains("Permission denied"), "{err}");
    // ... and leaves the live mount and its pidfile alone.
    let after = status();
    assert_eq!(after["state"], "live", "{after}");
    assert_eq!(after["pid"].as_u64(), Some(pid), "{after}");
    assert_eq!(after["daemon_alive"], true, "{after}");
    let err = env.avfs_fails(&["vault", "delete", "-y", "t"]);
    assert!(err.contains("is mounted"), "{err}");
    assert_eq!(fs::read(m.p("f")).unwrap(), b"data\n");
    fs::write(m.p("g"), b"x").unwrap();
    assert_eq!(fs::read(m.p("g")).unwrap(), b"x");

    // A daemon whose own mount fails (here: a mount point without write access) does not
    // remove a pidfile it never wrote, even when pointed at the live mount's.
    let run = env.path().join(".avfs/run");
    let pidfile = fs::read_dir(&run).unwrap().next().unwrap().unwrap().path();
    let record = fs::read(&pidfile).unwrap();
    env.vault("other");
    let locked = env.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let out = Command::new(avfs_bin())
        .env("HOME", env.path())
        .args(["mount", "other", locked.to_str().unwrap(), "--pidfile"])
        .arg(&pidfile)
        .output()
        .unwrap();
    if !out.status.success() {
        assert_eq!(fs::read(&pidfile).unwrap(), record, "pidfile changed");
    } else {
        // Running as root: the mount succeeded; clean it up.
        let _ = Command::new(avfs_bin())
            .env("HOME", env.path())
            .args(["unmount", locked.to_str().unwrap()])
            .output();
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    // Even without any pidfile, the mount table keeps the vault from being deleted.
    fs::remove_file(&pidfile).unwrap();
    let err = env.avfs_fails(&["vault", "delete", "-y", "t"]);
    assert!(err.contains("is mounted"), "{err}");
    // Put the record back so the normal unmount waits for the daemon.
    fs::write(&pidfile, &record).unwrap();
    drop(m);
    env.avfs(&["vault", "delete", "-y", "t"]);
}

/// A vault already mounted can be mounted again only read-only or with `--allow-shared`.
#[test]
fn second_mount_of_a_vault_needs_read_only_or_allow_shared() {
    require_fuse!();
    let env = Env::new();
    env.vault("v");
    let a = env.mount_at("v", "a", &[]);
    fs::write(a.p("f"), b"one").unwrap();

    let b = env.path().join("b");
    fs::create_dir_all(&b).unwrap();
    let err = env.avfs_fails(&["mount", "v", b.to_str().unwrap()]);
    assert!(err.contains("already mounted at"), "{err}");
    assert!(err.contains("--read-only"), "{err}");
    assert!(err.contains("--allow-shared"), "{err}");

    let ro = env.mount_at("v", "b", &["--read-only"]);
    assert_eq!(fs::read(ro.p("f")).unwrap(), b"one");
    let e = fs::write(ro.p("g"), b"x").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EROFS));
    drop(ro);

    let shared = env.mount_at("v", "c", &["--allow-shared"]);
    assert_eq!(fs::read(shared.p("f")).unwrap(), b"one");
    drop(shared);
    drop(a);

    // Once unmounted, the vault mounts normally again.
    let _again = env.mount_at("v", "b", &[]);
}

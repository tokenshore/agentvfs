# Changelog

All notable changes to AgentVFS (avfs) will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- FUSE mounts behave like a local POSIX filesystem for development tools:
  - symlinks (`symlink`, `readlink`) and hard links (`link`, real `nlink`, shared inode)
  - permission bits stored and enforced (`chmod`, exec bits, `create`/`mkdir` modes); `chown`
    stored; files default to the mounting user
  - nanosecond `mtime`/`ctime`/`atime`, settable with `utimensat`
  - `ftruncate` + shared `mmap` writes, sizes of open files visible to `stat`, `fallocate`
  - FIFOs and Unix sockets (`mkfifo`, `bind`)
  - files stay readable and writable through open handles after `unlink` or `rename`
  - stable inode numbers (never reused), `readdirplus`, negative lookup caching, attribute and
    entry caching with prompt invalidation when another process changes the vault
- `avfs mount` daemonises by default (`--foreground` to stay attached), records a pidfile under
  `~/.avfs/run/`, logs to `~/.avfs/logs/`, and exits when the mount goes away; `avfs unmount`
  waits for pending writes to be saved
- `avfs mount --scratch PATH`: serve build output or caches (`target`, `node_modules/.cache`)
  from a per-vault directory on local disk, outside the versioned store
- `avfs mount` options `--cache-ttl`, `--negative-ttl`, `--writeback-cache`, `--history`,
  `--pidfile`
- `avfs import`: keeps modes, nanosecond mtimes, symlinks and hard links; `--exclude`,
  `--gitignore`, `--include`, `--delete`, `--checksum`; incremental re-import (skips files whose
  size, mtime and mode are unchanged)
- `avfs vault delete` reclaims shared blobs only the deleted vault used (`--no-gc` to skip),
  removes its scratch directory, and refuses to delete a mounted vault
- `avfs mount --threads N` (or `$AVFS_THREADS`): serve FUSE requests on N threads, with saves of
  written files moved to a background thread. The default stays 1: on the machines measured, one
  thread was faster for every workload except parallel reads of many files
- `avfs mount --scratch PATH --scratch-seed`: when the vault already holds a real directory at
  `PATH`, copy it into the scratch directory once and link it, instead of failing
- `avfs status MOUNTPOINT`: reports `live`, `stale` or `not-mounted`, with the daemon's vault and
  pid (text, or JSON with `--json`)
- `avfs vault create --no-use`: create a vault without making it the current vault
- `AVFS_HOME` overrides `~/.avfs` for config, vaults, pidfiles, logs and scratch directories
- `tests/fuse_test.rs`: POSIX behaviour of real FUSE mounts (skipped without `/dev/fuse`)
- Stress tests for concurrent creates, renames and unlinks, and for git under parallel load,
  on single- and multi-threaded mounts
- `scripts/bench-agents-vs-worktrees.sh`: per-agent checkout benchmark against git worktrees, fuse-overlayfs and `cp -a` on real repos ([results](docs/benchmarks/agents-vs-worktrees.md))
- LMDB storage backend with Tantivy full-text search (optional feature: `lmdb-backend`)
- Sled storage backend with Tantivy full-text search (optional feature: `sled-backend`)
- Comprehensive test suite with unit and integration tests
- CLI integration tests for `avfs grep` and `avfs find` covering patterns, filters, limits and `--json` output
- GitHub Actions CI/CD pipelines for automated testing and releases
- Root-level `install.sh` script for easy installation with `--features` and `--quiet` options
- Root-level `release.sh` script for release automation with `--no-tag` option
- Man page documentation (`man/avfs.1`)
- Homebrew formula (`packaging/homebrew/avfs.rb`)
- AUR PKGBUILD (`packaging/aur/PKGBUILD`)
- `CONTRIBUTING.md` with contribution guidelines

### Fixed
- `avfs proxy exec` no longer fails with `UNIQUE constraint failed: snapshots.name` when two
  runs on the same vault start within the same second: automatic checkpoint names now have
  millisecond precision (`checkpoint-YYYYMMDD-HHMMSS-mmm`) and get a `-2`, `-3`, ... suffix if
  the name is already taken (#37)
- A failed `avfs mount` over a live mount no longer deletes the live mount's pidfile (after
  which `vault delete` deleted a vault that was still mounted). A mount daemon removes only a
  pidfile it wrote that still records its own pid.
- `avfs mount` over a live avfs mount fails early with "already mounted (vault X, pid N); use
  avfs unmount first" instead of fusermount3's "Permission denied".
- `avfs vault delete` checks the kernel mount table (Linux), not only pidfiles, before deleting.
- The agents-vs-worktrees bench timed a `cp -a node_modules` with the ext4 `npm ci` baseline;
  it now times `npm ci` alone. Corrected ratio: about 1.9x (1.89x re-measured), not 1.8x.
- Reads through a mount are ranged: large files are no longer re-read in full for every
  `read()` (64 MiB cold sequential read: 20 MiB/s -> ~480 MiB/s)
- Writes stream to a temp file and into the store in bounded chunks instead of buffering whole
  files in memory
- `readdirplus` no longer hands the kernel stale sizes for files written after the directory was
  opened (parallel `rustc` builds failed with "failed to map object file")
- FUSE `rename` now replaces an existing destination (rename(2) semantics) instead of failing with `EEXIST`, so `git commit`, `git config` and editors' atomic saves work inside a mount; honours `RENAME_NOREPLACE`

### Changed
- `avfs mount` refuses a second mount of a vault that is already mounted, unless it is
  `--read-only` (new alias of `--readonly`) or `--allow-shared` (unsafe for two writers).
- Mount sources are now `avfs:<vault>@<avfs home>`, so mounts from different avfs homes with
  the same vault name are told apart.
- Mount support (`fuse` feature) is on by default on Unix; fuser 0.21 needs no libfuse on Linux.
  Build with `--no-default-features` to leave it out. Windows builds never include it
- fuser 0.14 -> 0.21
- Small-file writes through a mount are about 2 times faster: files up to 128 KiB are buffered in
  memory instead of a temp file, SQLite statements (including savepoints and blob reclaim) are
  cached, metadata is group-committed every 20 ms instead of 5 ms (`fsync` still commits at
  once), and WAL checkpoints run as passive checkpoints from a separate connection
- Blob reads use a pool of read-only SQLite connections (WAL), so reads do not wait on the
  writer connection
- SQLite schema v6 (migrated automatically): stable file ids double as inode numbers; new
  columns for mode, owner, nanosecond times, hard-link inode and symlink target
- Mount writes are grouped into short transactions (committed every 20 ms and on `fsync`), and a
  file's history version is no longer recorded on every save unless `--history` is given
- A mount's new content goes to the vault's own blob table, not the shared `blobs.avfs`, so many
  agents can write at once without contending for one SQLite writer
- Updated documentation for new backend support
- Improved error handling with Sled, LMDB, and Tantivy error types
- Enhanced install.sh with feature selection and quiet mode
- Enhanced release.sh with CHANGELOG extraction for release notes

## [0.1.0] - 2024-01-15

### Added
- Initial release of AgentVFS
- SQLite storage backend with WAL mode
- Full-text search using FTS5
- Core file operations: ls, mkdir, rmdir, touch, write, cat, cp, mv, rm, pwd, tree
- Automatic versioning on every write
- Version history: log, checkout, revert, diff
- Content search: search, grep, find
- Tags system: tag, untag, tag management
- Custom metadata: meta get/set
- Import/Export: import, export with recursive support
- External commands: exec with temp file extraction
- Maintenance: prune, gc, compact, maintain, stats
- Agent integration: --json flag, snapshots, quotas, audit log
- Interactive shell with tab completion and history
- FUSE mount support (optional feature)

### Security
- Symlink security checks on import
- Quota enforcement to prevent runaway usage

[Unreleased]: https://github.com/tokenshore/agentvfs/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/tokenshore/agentvfs/releases/tag/v0.1.0

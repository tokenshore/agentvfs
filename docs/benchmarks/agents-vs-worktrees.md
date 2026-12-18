# agentvfs vs git worktrees: per-agent checkouts on real repos

How expensive is it to give one more parallel coding agent its own checkout of a real,
dependency-heavy repository? This compares agentvfs with the usual alternatives on two
real projects, measured per extra agent.

The benchmark was run twice. The first run found that agentvfs mounts could not host a real
install or build tree. The `agent-ready` branch fixed the gaps that run found. This page
reports the second run, with the first run's agentvfs numbers alongside as "before".

- Script: [`scripts/bench-agents-vs-worktrees.sh`](../../scripts/bench-agents-vs-worktrees.sh)
  (tables: [`scripts/bench-agents-vs-worktrees-report.py`](../../scripts/bench-agents-vs-worktrees-report.py))
- Raw data, current run: [`agents-vs-worktrees.csv`](agents-vs-worktrees/agents-vs-worktrees.csv),
  [`avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv), [`env.txt`](agents-vs-worktrees/env.txt)
- Raw data, first run: [`agents-vs-worktrees-before.csv`](agents-vs-worktrees/agents-vs-worktrees-before.csv),
  [`avfs-probes-before.csv`](agents-vs-worktrees/avfs-probes-before.csv),
  [`env-before.txt`](agents-vs-worktrees/env-before.txt),
  [`avfs-probes-before-rename-fix.csv`](agents-vs-worktrees/avfs-probes-before-rename-fix.csv)

## Summary

- **Every agentvfs correctness probe now passes.** That covers symlinks (`node_modules/.bin`), hard
  links, exec bits, nanosecond mtimes, `ftruncate` with shared `mmap`, git, `npm ci` inside the
  mount, and `cargo build` with `target/` inside the mount. In the first run, six of them failed.
- **A JS agent is ready in 2.0 s and costs about 8 MiB.** A worktree with a shared npm cache takes
  4.1 s and 265 MiB. The JS build in the mount now takes 1.97 s, against 1.84 s in a worktree;
  before, it took 7.1 s and only ran with a workaround. `rg -uu` over `node_modules` went from
  2.9 s to 0.63 s. It is still about 20 times slower than ext4.
- **A Rust agent with the warm `target/` inside its fork (`avfs-full`) is ready in 0.27 s.** That
  matches fuse-overlayfs and `cp -a`, and the fork costs 1.6 MiB instead of 604 MiB. Each
  incremental rebuild costs about 3.0 s, against 0.7 s in a worktree with a shared target and
  2.6 s in overlay or `cp`. For an agent that rebuilds often, keep `target/` on local disk: either
  a shared `CARGO_TARGET_DIR` (the `avfs` row: 1.15 s per rebuild) or `--scratch target`.
- **fuse-overlayfs is still as cheap and slightly faster.** agentvfs now matches it on JS ready
  time and Rust ready time. It is a little behind on Rust rebuilds inside the mount (2.97 s against
  2.63 s) and on dependency-wide search. agentvfs adds checkpoints and rollback, a portable vault
  per agent, change summaries and the proxy policy boundary. Overlay works on any directory
  without an import step.
- **Agents do not contend with each other.** Each fork writes new content into its own vault
  file. Eight agents unpacking the same tree at once took 0.56 s, against 0.45 s for one. A
  single fork still writes small files about 10 times slower than ext4.
- **Copy-on-write snapshots (reflink / clonefile) were not measured.** See
  [the CoW gap](#copy-on-write-snapshots-not-measured).

## Setup

| | |
|---|---|
| Machine | 12th Gen Intel i9-12950HX (24 threads), 62 GiB RAM |
| OS / FS | Linux 7.0.0-44-generic, ext4 (`rw,relatime`) root; all work on that ext4 |
| Tools | git 2.53.0, node v26.7.0 / npm 11.19.0, rustc/cargo 1.97.1, ripgrep 15.1.0, fuse-overlayfs 1.13-dev, fusermount3 3.18.2 |
| agentvfs, current | `agent-ready` branch at `9a20689` (0.1.8), `--release --features fuse`, SQLite backend, `--shared-blob` |
| agentvfs, before | `e085295` (0.1.8) + the rename fix, same build flags |
| Not installed | sccache, hyperfine (timing is `date +%s.%N` around each command) |
| JS repo | `console-tokenshore-dev`: Astro 7 + Tailwind 4, npm, 57 tracked files, `node_modules` 263 MiB / 13.8k files |
| Rust repo | `api-tokenshore-dev`: 11-crate workspace, 164 tracked files; check target `cargo check -p ts-store` (sqlx, proc macros, build scripts; ~18 s cold, 595 MiB `target/`). The edit lands in `ts-core`, which `ts-store` depends on. |

Each case was run 3 times. Cells show the median, with min–max when the spread is 10% or more.
Both repos were cloned into a scratch directory with `git clone --no-hardlinks`, and the source
repos were never written to. Both runs used the same machine, toolchain and repository commits.

### Methods

| id | what one extra agent gets |
|---|---|
| `wt-cold` | `git worktree add`, then a cold dependency install. JS: `npm ci` with an empty per-agent npm cache (network). Rust: a fresh per-agent `target/`. |
| `wt-shared` | `git worktree add` + shared caches. JS: `npm ci --prefer-offline` from one warm shared npm cache. Rust: one warm shared `CARGO_TARGET_DIR`. `CARGO_HOME` is the user default and shared in every method. |
| `wt-sparse` | Like `wt-shared`, but the worktree uses cone sparse-checkout (`crates/ts-store crates/ts-core migrations`). Rust only: the JS build needs every tracked file. |
| `avfs` | The warm checkout is imported once into a `--shared-blob` base vault with `avfs import -r`. Each agent then runs `avfs vault fork base agent-N` and `avfs mount agent-N <dir>`. JS: the vault includes `node_modules`, and the build is plain `npm run build`. Rust: the vault holds the sources (`--exclude target`), and `CARGO_TARGET_DIR` is the shared warm target on ext4, the same setup as in the first run. |
| `avfs-full` | Rust only. The base vault also holds the warm `target/`. Cargo builds with `target/` inside the agent's mount, so each fork inherits the warm target copy-on-write. |
| `overlay` | Rootless `fuse-overlayfs` with `lowerdir` set to the warm base checkout (sources plus `node_modules` or `target/`) and a per-agent upper dir. |
| `cp` | `cp -a` of the warm base checkout, including `node_modules` or `target/`. This is the upper bound on disk. |

### Metrics

- **create**: time to make agent A's checkout. For avfs this covers both fork and mount, until
  `avfs mount` returns with the mount ready.
- **install**: dependency install. It is 0 where the method inherits warm dependencies.
- **first build**: JS `npm run build` (`astro build`); Rust `cargo check -p ts-store`.
- **edit + rebuild**: append a line to `src/pages/index.astro` or `crates/ts-core/src/lib.rs`, then
  run the same build again.
- **agent search workload**:
  - `rg` respecting `.gitignore` (`TODO|FIXME|export|fn `);
  - `rg -uu -l` across everything, including `node_modules`, `.git` and `target/`;
  - `git status --porcelain`;
  - `git diff` after the edit.
- **disk**:
  - `du -skx` of what the agent owns (a single `du` call, so hardlinks are counted once):
    - worktree: the worktree, plus the per-agent cache or target for `wt-cold`;
    - avfs: the fork's `.avfs` file plus its WAL and SHM files. New content written in the mount
      lives in this file;
    - overlay: the upper and work dirs.
  - The change in `df` across creating agents A and B and building A. This number is noisy,
    because other processes were writing to the same filesystem.
  - Shared caches are reported once, in the setup table.
- **isolation**: whether a file written in A shows up in B, and whether a branch created in A
  shows up in B.

## Results

### One-off setup (shared by all agents)

| | JS | Rust |
|---|---|---|
| Base cold install / build | `npm ci` (empty cache, network) 3.9 s; `astro build` 2.0 s | `cargo check -p ts-store`, cold target 18.6 s, no-op 0.14 s |
| Shared caches | npm cache 69 MiB; base `node_modules` 263 MiB | warm target 595 MiB |
| agentvfs base import | **1.45 s** (before: 6.7 s) → vault metadata 5.2 MiB + blob store 222 MiB | sources: 0.16 s → 0.7 MiB + ~4 MiB of blobs; with `target/` (`avfs-full`): 2.5 s → 1.5 MiB + 589 MiB of blobs |
| agentvfs re-import, nothing changed | 0.16 s (incremental: size, mtime and mode match) | 0.07 s |

### JS (Astro, npm): time per extra agent, in seconds

| method | create | install | first build | ready¹ | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.018 | 4.22 (3.92–4.43) | 1.82 | **6.1** | 1.39 | 0.012 | 0.028 | 0.011 | 0.008 |
| wt-shared | 0.018 | 2.25 | 1.84 (1.62–1.89) | **4.1** | 1.44 (1.20–1.56) | 0.011 | 0.029 | 0.010 | 0.008 |
| avfs | 0.033 | 0 | 1.97 (1.96–2.20) | **2.0** | 1.58 | 0.015 | 0.633 | 0.017 | 0.009 |
| *avfs, before²* | *0.040* | *0* | *7.11* | ***7.2*** | *6.22* | *0.029* | *2.93* | *0.032* | *0.015* |
| overlay | 0.018 | 0 | 2.00 | **2.0** | 1.47 | 0.012 | 0.298 (0.28–0.45) | 0.012 | 0.009 |
| cp | 0.427 (0.35–0.67) | 0 | 1.63 (1.45–1.64) | **2.1** | 1.44 | 0.011 | 0.029 | 0.010 | 0.007 |

¹ ready = create + install + first build.
² First run. The build had to call the CLI by path (`node node_modules/astro/bin/astro.mjs
build`), because `node_modules/.bin` was empty.

### JS: disk per extra agent (MiB)

| method | checkout | after install + build | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 0.7 | 334 (263 `node_modules` + 69 private npm cache) | 341 |
| wt-shared | 0.7 | 265 | 272 |
| avfs | 5.2 | 8.2 | 20 |
| *avfs, before* | *5.8* | *9.8* | *17* |
| overlay | 0.0 | 2.1 | 9 |
| cp | 267 | 267 | 540 |

### Rust (cargo workspace): time per extra agent, in seconds

| method | create | first `cargo check` | ready | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.039 | 18.0 | **18.0** | 0.70 | 0.012 | 0.011 | 0.016 | 0.008 |
| wt-shared | 0.034 | 2.64 | **2.7** | 0.66 | 0.012 | 0.011 | 0.017 | 0.008 |
| wt-sparse | 0.021 | 2.49 | **2.5** | 0.70 (0.57–0.89) | 0.012 | 0.010 | 0.010 | 0.013 |
| avfs³ | 0.033 | 2.10 (2.00–2.48) | **2.1** | 1.15 (1.12–1.29) | 0.023 | 0.059 (0.05–0.08) | 0.043 | 0.010 |
| *avfs, before³* | *0.052* | *2.21* | ***2.3*** | *1.36* | *0.066* | *0.201* | *0.089* | *0.023* |
| avfs-full⁴ | 0.032 | 0.24 | **0.27** | 2.97 | 0.021 | 0.368 (0.31–0.38) | 0.044 | 0.010 |
| overlay | 0.017 | 0.25 (0.24–0.29) | **0.26** | 2.63 | 0.018 | 0.089 | 0.024 | 0.010 |
| cp | 0.228 | 0.19 (0.15–0.21) | **0.42** | 2.58 | 0.012 | 0.016 | 0.016 | 0.007 |

³ With `CARGO_TARGET_DIR` set to the shared warm target on ext4, outside the mount.
⁴ With `target/` inside the mount, inherited warm from the base vault. In the first run this
was impossible: `cargo check` failed within about 1 s.

In `wt-shared`, `wt-sparse` and `avfs`, workspace crates are rechecked in a new checkout (about
2 s). The shared target's fingerprints were last written for another checkout. `avfs-full`,
`overlay` and `cp` inherit the base's own `target/` and its mtimes, so their first check is a
no-op. Import keeps nanosecond mtimes, so for agentvfs this also holds inside a fork.

Edit + rebuild costs about 2.6 s in every method that inherits a warm `target/` (`overlay`,
`cp`, `avfs-full`), against about 0.7 s with a shared target. The cost follows the inherited
incremental-compilation state, not the filesystem: `cp -a` on plain ext4 shows it too. On top
of that, the mount adds about 0.35 s per rebuild (2.97 s against 2.63 s for overlay). The mount
serves every request on one thread, and rustc's incremental cache writes many small files.

### Rust: disk per extra agent (MiB)

| method | checkout | after `cargo check` | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 2.7 | 598 (private `target/`) | 601 |
| wt-shared | 2.7 | 2.7 (+ growth of the shared target) | 6 (5–33) |
| wt-sparse | 0.9 | 0.8 | 3 (2–7) |
| avfs | 0.7 | 0.7 | 1.4 |
| avfs-full | 1.6 | 1.6 | 3.2 |
| overlay | 0.0 | 0.0 | 0.1 |
| cp | 604 | 604 | 1208 |

### Isolation (both repos)

| method | A's new file visible in B | A's new branch visible in B |
|---|---|---|
| wt-cold / wt-shared / wt-sparse | no | **yes**: worktrees share `.git` (refs, stash, config, hooks), and two agents cannot check out the same branch |
| avfs / avfs-full | no | no (every fork has its own copy of `.git`) |
| overlay | no | no (`.git` writes go to the agent's upper dir) |
| cp | no | no |

Shared caches have their own coupling. A shared `CARGO_TARGET_DIR` serialises concurrent
`cargo` runs on its lock. A shared npm cache is safe for concurrent use. agentvfs forks read
base content from the shared `blobs.avfs` store but write new content into their own vault file,
so agents do not queue behind one SQLite writer (see the `concurrent_writers` probe).

## agentvfs correctness probes

Each probe ran inside a fresh fork of the JS base vault, or of the Rust one for the Rust rows.
The full list is in [`avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv). The first run's
list is in [`avfs-probes-before.csv`](agents-vs-worktrees/avfs-probes-before.csv).

| probe | before | now |
|---|---|---|
| `node_modules/.bin` after import | **0 of 18 entries** | 18 of 18 |
| `npm run build` | **fails**: `astro: not found` | ok |
| `ln -s` / `ln` | **EPERM** | ok; `nlink` 2 |
| `chmod 755` + exec | **mode stays 644**, exec gives EACCES | ok |
| exec bits after import | **3 `mode change 100755 => 100644`** in `git diff` | none |
| `git status` right after fork + mount | (mode changes) | clean |
| mtime preserved on import | **no**: import time, 1 s resolution | ok, to the nanosecond |
| `utimensat` with nanoseconds | **ignored** | ok (`st_mtime_ns` 981173106123456789) |
| `ftruncate` + shared `mmap` write | **fails**: `fstat` reports 0, SIGBUS | ok |
| `mmap` read | ok | ok |
| `rename` over an existing file | ok after the rename fix | ok |
| `O_APPEND` | ok | ok |
| `fs.watch` on a write through the same mount | ok | ok |
| `fs.watch` on a write by another process (`avfs write` into the vault) | not tested | **not seen**: see [watchers](#file-watchers) |
| `git add` + `git commit` inside the mount | ok after the rename fix | ok |
| 6 MiB file read (`cat`) | 0.18 s (ext4 0.009 s) | 0.016 s (ext4 0.009 s) |
| `npm ci` inside the mount | **fails** after 74 s (EPERM on `symlink`), leaving the fork broken | ok, 6.8 s (ext4 3.1 s); the build afterwards takes 1.9 s |
| cold `cargo check` with an empty `target/` inside the mount | **fails** in about 1 s (`ld` SIGBUS) | ok, 21.0 s (ext4 about 18.5 s) |
| full `cargo build` (codegen, archives, linking) with `target/` inside the mount | not possible | ok, 19.5 s (ext4 19.3 s) |
| cold `cargo check` with `mount --scratch target` | n/a | ok, 17.7 s; `git status` clean |
| 1 / 4 / 8 agents unpacking 1553 entries at once, each in its own fork | not tested | 0.45 / 0.45 / 0.56 s (ext4 dirs: 0.05 / 0.04 / 0.05 s) |

Beyond these probes, `tests/fuse_test.rs` runs the same kinds of checks against real mounts in
CI. A [pjdfstest](https://github.com/pjd/pjdfstest) subset was also run as a regular user, on
an avfs mount and on ext4: `chmod`, `link`, `mkdir`, `open`, `rename`, `rmdir`, `symlink`,
`truncate`, `ftruncate`, `unlink`, `utimensat` and `posix_fallocate`, about 7000 assertions.
Many assertions need root, so both filesystems fail some. The mount fails exactly the same
assertions as ext4, plus one: `open/25.t` creates a file over 2 GiB, which the SQLite blob store
cannot hold.

### File watchers

inotify works for changes made through the mount, which is how an agent and its tools write.
Dev servers, `cargo watch`, `tsc --watch` and test watchers all see their own edits. FUSE cannot
raise inotify events for changes that reach the vault some other way. Examples are `avfs write`,
`avfs import` into a mounted vault, and `avfs checkpoint restore`. The mount does show the new
content within about 0.25 s, but watchers are not woken. If a workflow depends on noticing those
changes, switch the watcher to polling: `CHOKIDAR_USEPOLLING=1`, `WATCHPACK_POLLING=true`,
`watchexec --poll` or `cargo watch --poll`.

## Issues found in the first run, and their status

1. **`rename(2)` onto an existing path failed with EEXIST.** *Fixed before the first run.* The
   replace is now a single atomic transaction, and `RENAME_NOREPLACE` is honoured. A directory
   can no longer be moved into itself (EINVAL).
2. **No symlinks.** *Fixed.* The mount implements `symlink` and `readlink`, and `import`
   stores symlinks as symlinks without following them.
3. **No hardlinks.** *Fixed.* The mount implements `link`. Names that share an inode share
   content, attributes and the inode number, and `nlink` is real. Import keeps hard links that
   exist on disk.
4. **No file modes.** *Fixed.* Permission bits are stored on import, `create`, `mkdir` and
   `chmod`, and the kernel enforces them (`default_permissions`). Owner and group default to the
   mounting user, and `chown` is stored.
5. **mtimes not preserved, 1 s resolution.** *Fixed.* mtime, ctime and atime have nanosecond
   resolution. Import keeps them, and `utimensat` sets them. Writes move mtime and ctime;
   metadata changes move ctime.
6. **`getattr` ignored open, dirty writes.** *Fixed.* Writes go to a per-inode spill file, and
   every attribute reply reports its size and mtime. `ftruncate` followed by a shared `mmap`
   write works, so linkers work.
   - This also exposed a second bug, now fixed: `readdirplus` served sizes from the listing taken
     at `opendir`. Parallel `rustc` processes then saw zero-length object files.
7. **Reads were O(file size) per `read()`.** *Fixed.* Reads are ranged, through SQLite
   incremental blob I/O. Files over 1 MiB are copied forward once into a per-open read cache,
   because opening a blob handle at an offset walks the blob's page chain. A cold 64 MiB
   sequential read went from 20 MiB/s to about 480 MiB/s. Unchanged files keep the kernel page
   cache across opens (`FOPEN_KEEP_CACHE`).
8. **Writes buffered whole files in memory.** *Fixed.* Writes stream into an unnamed temp file.
   On `flush`, `fsync` or close, that file is hashed and stored in 1 MiB chunks, so memory use is
   bounded. Metadata changes are grouped into transactions committed every 5 ms and on `fsync`.
9. **Shared blob store not reclaimed; one writer for every fork.** *Fixed.* `vault delete`
   reclaims shared blobs that only that vault used, and `avfs gc` covers both stores. A mount
   writes new content into its own vault file, and drops a blob as soon as nothing references
   it. Eight agents writing at once scale almost flat (see probes).
10. **No import excludes, not incremental.** *Fixed.* `import` has `--exclude`, `--gitignore`,
    `--include` (for example, to keep `node_modules` while honouring `.gitignore`), `--delete` and
    `--checksum`. Re-importing skips files whose size, mtime and mode match: 0.16 s for the JS
    repo. Import itself went from 6.7 s to 1.45 s.
11. **`avfs mount` blocked forever and survived `fusermount3 -u`.** *Fixed.* `avfs mount` starts
    a daemon and returns once the mount is ready. The daemon writes a pidfile, saves pending
    writes, and exits when the mount goes away by any route. `avfs unmount` waits for it.
    `--foreground` keeps the old attached behaviour, with clean exit on SIGINT and SIGTERM.

Also new:

- `mount --scratch PATH` serves build output or caches from a per-vault directory on local disk,
  outside the versioned store and checkpoints. The path is also added to the vault's
  `.git/info/exclude`.
- FIFOs and Unix sockets are supported.
- `readdirplus`, negative lookup caching and 60 s attribute and entry TTLs are used. Changes made
  by another process are invalidated within about 0.25 s.

Remaining gaps:

- **Small-file write throughput.** The mount is about 10 times slower than ext4 for bursts of
  file creates (0.45 s against 0.05 s for 1553 files), and about 2 times slower for `npm ci`.
  The FUSE loop is single-threaded and every new file is hashed and inserted into SQLite.
- **Rust incremental rebuilds with `target/` inside the mount** cost about 0.35 s more than
  overlay. Use `--scratch target` or a `CARGO_TARGET_DIR` on local disk for agents that compile
  in a tight loop.
- **`rg -uu` over all of `node_modules`** is about 20 times slower than ext4 (0.63 s against
  0.03 s), and about 2 times slower than overlay.
- **Files are limited to 2 GiB.** This is the SQLite blob limit.
- **Not implemented:** extended attributes, device nodes and inotify events for out-of-band vault
  changes.
- **`vault fork` copies the vault file.** Copying is cheap, because the file holds metadata
  only (1–5 MiB here), but there is no CoW clone on ext4.

## Where agentvfs wins and loses

| agent type | verdict |
|---|---|
| **Edit-only / review** (read, `rg`, edit, `git diff`/`commit`, no installs or builds) | **agentvfs fits well.** Create time is about 30 ms and disk about 1–8 MiB per agent. Isolation is full, `.git` included, unlike worktrees, and checkpoints and rollback come on top. Ignore-respecting `rg` and `git` stay under 50 ms. |
| **JS/TS build and test** (`npm run build`/`test`, occasional `npm ci`) | **agentvfs fits well now.** Ready in 2.0 s, against 4.1 s for a worktree with a shared npm cache, at 8 MiB instead of 265 MiB. Builds run at near-worktree speed. `npm ci` inside the mount works, at about 2 times ext4. It is equal to fuse-overlayfs on time, with checkpoints. |
| **Rust, few builds** (verify a change, run tests once or twice) | **agentvfs with the warm `target/` in the base vault (`avfs-full`).** Ready in 0.27 s and 1.6 MiB per agent, against 2.7 s for a worktree with a shared target. |
| **Rust, tight edit-compile loop** | **agentvfs for the sources, `target/` on local disk.** Use `--scratch target` (private, cold), or a shared warm `CARGO_TARGET_DIR` (the `avfs` row: ready in 2.1 s, 1.15 s per rebuild, ~1 MiB per agent). Worktree + shared target is still the fastest per rebuild (0.66 s). A shared target serialises concurrent cargo runs in every method. |
| **Many files written per step** (code generators, large installs) | Works, but the mount is about 10 times slower than ext4 on bursts of small-file creates. If that dominates, prefer a worktree or overlay. |

fuse-overlayfs remains a strong choice on Linux when all that is needed is a cheap isolated
copy of a warm directory. Choose agentvfs when you also want checkpoints and rollback, per-agent
vaults you can keep, move or diff, or the proxy policy and change summaries.

## Copy-on-write snapshots (not measured)

On a filesystem with reflinks (btrfs, XFS with `reflink=1`, APFS `clonefile`), each agent could
get a CoW copy of the warm checkout, including `node_modules` and `target/`. agentvfs's own
`vault fork` also tries CoW cloning for the vault file (`clone_path` in
`src/runtime/workspace.rs`). Its output reported `full copy` on this machine.

This machine's root filesystem is ext4, and there is no root access to mount a btrfs or XFS loop
device, so **no CoW numbers were taken and none are estimated here.** In principle, CoW should
combine `cp -a`'s isolation and build speed with near-overlay disk cost, without a FUSE hop. It
is the obvious next row to add on a btrfs or XFS host: add a `cp --reflink=always` method to the
script.

## Caveats

- The JS repo is small (57 tracked files). Almost all of its weight is in `node_modules`, so this
  measures dependency handling, not checkout size. Sparse checkout was skipped for it.
- `wt-cold` npm installs used the network, and the timings vary with it. All other JS installs
  were offline from the warm shared cache.
- Methods ran sequentially, in the order listed, in one process. The shared Rust target got
  slightly warmer as runs went on. Page cache was warm for every method.
- Δ`df` is affected by other processes writing to the same filesystem during the run. Prefer the
  `du` columns.
- The main tables run one agent at a time. Concurrency was measured only by the
  `concurrent_writers` probe (file writes) and not for builds. Cargo's target lock contention
  was not measured.
- The "before" rows come from the first run, on the same machine and toolchain, but on a
  different day.

## Reproduce

```bash
cargo build --release --features fuse
RG=$(command -v rg) ./scripts/bench-agents-vs-worktrees.sh \
  --js ../console-tokenshore-dev \
  --rs ../api-tokenshore-dev \
  --rs-sibling ../../tokenshore/tidemill=/path/to/tidemill \
  --avfs target/release/avfs --reps 3 --out bench-results
python3 scripts/bench-agents-vs-worktrees-report.py bench-results/agents-vs-worktrees.csv \
  --before docs/benchmarks/agents-vs-worktrees/agents-vs-worktrees-before.csv
```

`--rs-sibling` clones out-of-repo path dependencies next to each checkout. The Rust workspace
used here depends on `../../tokenshore/tidemill/crates/tidemill-work`. Everything is created in
a scratch directory: every FUSE mount is unmounted and the directory is deleted on exit. Peak
extra disk for these two repos is a few GiB (two copies of the 595 MiB Rust target during the
`cp` method, the shared target, and an agentvfs blob store of about 0.8 GiB). The script stops
if free space falls below `--min-free-gb` (default 15).

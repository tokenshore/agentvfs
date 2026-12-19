# agentvfs vs git worktrees: per-agent checkouts on real repos

How expensive is it to give one more parallel coding agent its own checkout of a real,
dependency-heavy repository? This compares agentvfs with the usual alternatives on two
real projects, measured per extra agent.

The benchmark has been run three times:

1. **before**: the first run. It found that agentvfs mounts could not host a real install or
   build tree.
2. **agent-ready**: after the `agent-ready` branch fixed the gaps the first run found.
3. **after threading**: after the mount moved to fuser 0.21, gained optional multi-threaded
   request handling (`mount --threads N`) and had its per-file write cost cut. This page reports
   this run. The earlier runs' agentvfs numbers appear alongside.

The third run was taken on a much busier machine (load average 16 to 23 on 24 threads, against
about 10 for the second run), so every method, plain ext4 worktrees included, was slower than
in the second run. Compare agentvfs with the other methods **within a run**, not absolute
seconds across runs.

- Script: [`scripts/bench-agents-vs-worktrees.sh`](../../scripts/bench-agents-vs-worktrees.sh)
  (tables: [`scripts/bench-agents-vs-worktrees-report.py`](../../scripts/bench-agents-vs-worktrees-report.py))
- Raw data, after threading: [`agents-vs-worktrees.csv`](agents-vs-worktrees/agents-vs-worktrees.csv),
  [`avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv), [`env.txt`](agents-vs-worktrees/env.txt);
  the paired 1-thread / 4-thread runs:
  [`agents-vs-worktrees-threads1.csv`](agents-vs-worktrees/agents-vs-worktrees-threads1.csv),
  [`agents-vs-worktrees-threads4.csv`](agents-vs-worktrees/agents-vs-worktrees-threads4.csv)
- Raw data, agent-ready: [`agents-vs-worktrees-agent-ready.csv`](agents-vs-worktrees/agents-vs-worktrees-agent-ready.csv),
  [`avfs-probes-agent-ready.csv`](agents-vs-worktrees/avfs-probes-agent-ready.csv),
  [`env-agent-ready.txt`](agents-vs-worktrees/env-agent-ready.txt)
- Raw data, before: [`agents-vs-worktrees-before.csv`](agents-vs-worktrees/agents-vs-worktrees-before.csv),
  [`avfs-probes-before.csv`](agents-vs-worktrees/avfs-probes-before.csv),
  [`env-before.txt`](agents-vs-worktrees/env-before.txt),
  [`avfs-probes-before-rename-fix.csv`](agents-vs-worktrees/avfs-probes-before-rename-fix.csv)

## Summary

- **Every agentvfs correctness probe passes**, as in the agent-ready run. That covers symlinks
  (`node_modules/.bin`), hard links, exec bits, nanosecond mtimes, `ftruncate` with shared
  `mmap`, git, `npm ci` inside the mount, and `cargo build` with `target/` inside the mount.
  In the first run, six of them failed.
- **Small-file writes got faster; builds and search did not change measurably.** One agent
  unpacking 1553 entries took 0.32 s (agent-ready: 0.45 s), and eight at once 0.46 s (0.56 s),
  even on the busier machine. `npm ci` inside the mount takes about 1.9 times as long as on
  ext4 (1.89× in an independent re-measurement; the 1.8× and 2.2× recorded in the runs used an
  inflated ext4 baseline, see [the correction](#correction-npm-ci-baseline)). Build, rebuild and search times stayed in the same ratio to
  fuse-overlayfs as in the agent-ready run.
- **Multi-threaded request handling is available but off by default.** With `--threads 4`, JS
  builds and `rg -uu` were a little faster in one paired run, Rust rebuilds with `target/` in
  the mount were not, and every small-file write micro-benchmark was slower. Metadata writes
  serialise on the vault's SQLite connection, so extra request threads mostly add hand-off cost.
  See [threads](#one-thread-or-four).
- **A JS agent is ready in about the time of one build and costs about 7 MiB.** A worktree with
  a shared npm cache also has to run `npm ci` and costs 265 MiB.
- **A Rust agent with the warm `target/` inside its fork (`avfs-full`) is ready in 0.32 s**, at
  1.6 MiB instead of 604 MiB for `cp -a`. Each incremental rebuild costs about 8% more than
  fuse-overlayfs (2.87 s against 2.66 s; agent-ready: 13%). For an agent that rebuilds often,
  keep `target/` on local disk: either a shared `CARGO_TARGET_DIR` (the `avfs` row) or
  `--scratch target`.
- **fuse-overlayfs is still as cheap and slightly faster** on dependency-wide search and Rust
  rebuilds. agentvfs adds checkpoints and rollback, a portable vault per agent, change summaries
  and the proxy policy boundary. Overlay works on any directory without an import step.
- **Copy-on-write snapshots (reflink / clonefile) were not measured.** See
  [the CoW gap](#copy-on-write-snapshots-not-measured).

## Setup

| | |
|---|---|
| Machine | 12th Gen Intel i9-12950HX (24 threads), 62 GiB RAM; shared with other work (load average 16–23 during the third run, about 10 during the second) |
| OS / FS | Linux 7.0.0-44-generic, ext4 (`rw,relatime`) root; all work on that ext4 |
| Tools | git 2.53.0, node v26.7.0 / npm 11.19.0, rustc/cargo 1.97.1, ripgrep 14.1.1 (15.1.0 in the earlier runs), fuse-overlayfs 1.13-dev, fusermount3 3.18.2 |
| agentvfs, after threading | `agent-ready` branch at `48644d5` (0.1.8), `--release` (FUSE is a default feature), SQLite backend, `--shared-blob`, default 1 request thread |
| agentvfs, agent-ready | `9a20689`, `--release --features fuse`, same options |
| agentvfs, before | `e085295` (0.1.8) + the rename fix, same build flags |
| Not installed | sccache, hyperfine (timing is `date +%s.%N` around each command) |
| JS repo | `console-tokenshore-dev`: Astro 7 + Tailwind 4, npm, 57 tracked files, `node_modules` 263 MiB / 13.8k files |
| Rust repo | `api-tokenshore-dev`: 11-crate workspace; check target `cargo check -p ts-store` (sqlx, proc macros, build scripts; ~18–25 s cold, 595 MiB `target/`). The edit lands in `ts-core`, which `ts-store` depends on. The third run used commit `c31a88f` (166 tracked files); the earlier runs used `f8bacf2` (164). |

Each case was run 3 times. Cells show the median, with min–max when the spread is 10% or more.
Both repos were cloned into a scratch directory with `git clone --no-hardlinks`, and the source
repos were never written to.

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
| Base cold install / build | `npm ci` (empty cache, network) 6.8 s; `astro build` 3.1 s | `cargo check -p ts-store`, cold target 24.9 s, no-op 0.18 s |
| Shared caches | npm cache 69 MiB; base `node_modules` 263 MiB | warm target 595 MiB |
| agentvfs base import | **1.91 s** (agent-ready: 1.45 s; before: 6.7 s) → vault metadata 5.2 MiB + blob store 222 MiB | sources: 0.19 s → 0.7 MiB + ~5 MiB of blobs; with `target/` (`avfs-full`): 2.9 s → 1.5 MiB + 589 MiB of blobs |
| agentvfs re-import, nothing changed | 0.20 s (incremental: size, mtime and mode match) | 0.09 s |

### JS (Astro, npm): time per extra agent, in seconds

| method | create | install | first build | ready¹ | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.031 (0.024–0.035) | 5.46 (5.34–8.35) | 2.55 (2.36–4.55) | **8.0** | 2.22 (1.67–2.57) | 0.014 | 0.093 | 0.010 | 0.008 |
| wt-shared | 0.018 | 4.18 (3.58–4.18) | 2.55 | **6.7** | 1.88 | 0.018 | 0.101 | 0.010 | 0.008 |
| avfs | 0.040 | 0 | 3.33 (3.06–4.21) | **3.4** | 2.26 (2.06–2.70) | 0.024 | 1.59 | 0.026 | 0.011 |
| *avfs, agent-ready²* | *0.033* | *0* | *1.97* | ***2.0*** | *1.58* | *0.015* | *0.633* | *0.017* | *0.009* |
| *avfs, before³* | *0.040* | *0* | *7.11* | ***7.2*** | *6.22* | *0.029* | *2.93* | *0.032* | *0.015* |
| overlay | 0.025 | 0 | 2.70 | **2.7** | 2.22 | 0.012 | 0.82 (0.61–1.67) | 0.016 | 0.012 |
| cp | 0.415 | 0 | 2.38 | **2.8** | 1.76 | 0.017 | 0.040 | 0.009 | 0.007 |

¹ ready = create + install + first build.
² Second run, on a less loaded machine: in that run wt-shared was ready in 4.1 s, overlay in 2.0 s
and its `rg -uu` took 0.30 s.
³ First run. The build had to call the CLI by path (`node node_modules/astro/bin/astro.mjs
build`), because `node_modules/.bin` was empty.

The JS first build in the mount varied most between runs: 3.33 s here against 2.70 s for
overlay, but 2.86 s against 2.42 s and 2.29 s against 2.34 s in the two paired runs below. Under
this load, treat agentvfs and overlay as equal on JS builds.

### JS: disk per extra agent (MiB)

| method | checkout | after install + build | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 0.7 | 334 (263 `node_modules` + 69 private npm cache) | 359 |
| wt-shared | 0.7 | 265 | 272 |
| avfs | 5.2 | 7.1 | 19 |
| *avfs, agent-ready* | *5.2* | *8.2* | *20* |
| *avfs, before* | *5.8* | *9.8* | *17* |
| overlay | 0.0 | 2.1 | 9 |
| cp | 267 | 267 | 540 |

### Rust (cargo workspace): time per extra agent, in seconds

| method | create | first `cargo check` | ready | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.036 | 23.4 | **23.4** | 0.80 | 0.015 | 0.016 | 0.018 | 0.008 |
| wt-shared | 0.028 | 2.92 | **2.9** | 0.83 | 0.018 | 0.014 | 0.016 | 0.006 |
| wt-sparse | 0.027 | 2.78 (2.73–3.48) | **2.8** | 0.74 (0.74–1.06) | 0.021 | 0.015 | 0.014 | 0.016 |
| avfs⁴ | 0.036 | 2.48 (2.16–2.52) | **2.5** | 1.28 | 0.031 | 0.065 | 0.030 | 0.011 |
| *avfs, agent-ready⁴* | *0.033* | *2.10* | ***2.1*** | *1.15* | *0.023* | *0.059* | *0.043* | *0.010* |
| *avfs, before⁴* | *0.052* | *2.21* | ***2.3*** | *1.36* | *0.066* | *0.201* | *0.089* | *0.023* |
| avfs-full⁵ | 0.037 | 0.28 (0.21–0.32) | **0.32** | 2.87 (2.70–3.12) | 0.023 | 0.354 (0.34–0.46) | 0.039 | 0.010 |
| *avfs-full, agent-ready⁵* | *0.032* | *0.24* | ***0.27*** | *2.97* | *0.021* | *0.368* | *0.044* | *0.010* |
| overlay | 0.017 | 0.25 | **0.27** | 2.66 | 0.017 | 0.072 | 0.021 | 0.010 |
| cp | 0.221 | 0.14 (0.14–0.21) | **0.36** | 2.43 (2.30–2.70) | 0.012 | 0.014 | 0.019 | 0.008 |

⁴ With `CARGO_TARGET_DIR` set to the shared warm target on ext4, outside the mount.
⁵ With `target/` inside the mount, inherited warm from the base vault. In the first run this
was impossible: `cargo check` failed within about 1 s.

In `wt-shared`, `wt-sparse` and `avfs`, workspace crates are rechecked in a new checkout (about
2 s). The shared target's fingerprints were last written for another checkout. `avfs-full`,
`overlay` and `cp` inherit the base's own `target/` and its mtimes, so their first check is a
no-op. Import keeps nanosecond mtimes, so for agentvfs this also holds inside a fork.

Edit + rebuild costs about 2.5–2.9 s in every method that inherits a warm `target/` (`overlay`,
`cp`, `avfs-full`), against about 0.8 s with a shared target. The cost follows the inherited
incremental-compilation state, not the filesystem: `cp -a` on plain ext4 shows it too. On top
of that, the mount adds about 0.2 s per rebuild (2.87 s against 2.66 s for overlay; 0.35 s in
the agent-ready run).

### Rust: disk per extra agent (MiB)

| method | checkout | after `cargo check` | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 2.8 | 598 (private `target/`) | 598 |
| wt-shared | 2.8 | 2.8 (+ growth of the shared target) | 6 (6–35) |
| wt-sparse | 0.9 | 0.8 | 2 (−3–5) |
| avfs | 0.7 | 0.7 | 1.5 |
| avfs-full | 1.6 | 1.6 | 3.2 |
| overlay | 0.0 | 0.0 | 0.1 |
| cp | 604 | 604 | 1209 |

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

### agentvfs: before / agent-ready / after threading

Because the machine load differed between runs, each agentvfs number is also shown as a ratio to
fuse-overlayfs (or ext4 for the probes) **from the same run**. Lower is better.

| metric | before | agent-ready | after threading |
|---|---|---|---|
| JS ready (s) | 7.2 | 2.0 | 3.4 |
| JS first build, ÷ overlay | (failed without a workaround) | 0.99 | 1.23 (paired runs: 1.18, 0.98 with 4 threads) |
| JS edit + rebuild, ÷ overlay | — | 1.07 | 1.02 |
| JS `rg -uu`, ÷ overlay | — | 2.1 | 1.9 |
| Rust `avfs-full` edit + rebuild, ÷ overlay | not possible | 1.13 | 1.08 |
| Rust `avfs-full` `rg -uu`, ÷ overlay | not possible | 4.1 | 4.9 |
| `npm ci` inside the mount, ÷ ext4 | failed | 2.2 (6.8 s / 3.1 s)\* | 1.8 (9.4 s / 5.2 s)\*; **1.89** re-measured (4.06 s / 2.15 s) |
| 1 agent unpacking 1553 entries (s) | — | 0.45 | **0.32** |
| 4 / 8 agents at once, each in its own fork (s) | — | 0.45 / 0.56 | **0.28 / 0.46** |
| 6 MiB file read, ÷ ext4 | 20 | 1.8 | 1.5 |
| JS disk per agent after build (MiB) | 9.8 | 8.2 | 7.1 |

\* The ext4 time in these runs is too high; see the
[correction](#correction-npm-ci-baseline) below.

The write-path changes behind the third column:

- files up to 128 KiB are buffered in memory instead of an unnamed temp file;
- SQLite statements on the hot path (savepoints, blob reclaim, the change counter) are cached;
- metadata is group-committed every 20 ms instead of 5 ms (`fsync` still commits immediately);
- WAL checkpoints run as passive checkpoints from a separate connection, once a second;
- blob reads use a pool of read-only SQLite connections, so they do not wait on the writer.

### One or four request threads

`avfs mount --threads N` (or `$AVFS_THREADS`) runs N FUSE request loops (fuser 0.21, with a
cloned `/dev/fuse` descriptor per loop and parallel directory operations). With more than one
thread, saving a closed file to the vault moves to a background thread; `fsync` still waits for
it. The same subset of methods was run twice in a row, once with each setting
([1 thread](agents-vs-worktrees/agents-vs-worktrees-threads1.csv),
[4 threads](agents-vs-worktrees/agents-vs-worktrees-threads4.csv)):

| | 1 thread | 4 threads |
|---|---|---|
| JS first build (overlay in the same run) | 2.86 s (2.42 s) | 2.29 s (2.34 s) |
| JS edit + rebuild (overlay) | 1.73 s (1.67 s) | 1.60 s (1.83 s) |
| JS `rg -uu` (overlay) | 0.66 s (0.37 s) | 0.51 s (0.41 s) |
| Rust `avfs-full` edit + rebuild (overlay) | 3.75 s (3.59 s) | 3.15 s (2.89 s) |
| Rust `avfs-full` `rg -uu` (overlay) | 0.60 s (0.10 s) | 0.24 s (0.10 s) |
| Micro-benchmark: unpack 1553 entries, 1 agent | about 0.22 s | about 0.30 s |
| Micro-benchmark: 8 agents at once | about 0.31 s | about 0.55 s |
| Micro-benchmark: `npm ci` in the mount | about 4.4 s | about 4.8 s |

Four threads help reads of many files (search, and builds that read much of `node_modules`) and
hurt bursts of small-file writes. Every create, rename and unlink is a SQLite write on the
vault's one connection, so extra threads queue on it and pay for the hand-off between threads.
The default stays at one thread; use `--threads 4` for read-heavy agents. The micro-benchmark
rows come from separate runs on the same machine and are medians of 5.

## agentvfs correctness probes

Each probe ran inside a fresh fork of the JS base vault, or of the Rust one for the Rust rows.
The full lists are in [`avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv),
[`avfs-probes-agent-ready.csv`](agents-vs-worktrees/avfs-probes-agent-ready.csv) and
[`avfs-probes-before.csv`](agents-vs-worktrees/avfs-probes-before.csv).

| probe | before | agent-ready | after threading |
|---|---|---|---|
| `node_modules/.bin` after import | **0 of 18 entries** | 18 of 18 | 18 of 18 |
| `npm run build` | **fails**: `astro: not found` | ok | ok |
| `ln -s` / `ln` | **EPERM** | ok; `nlink` 2 | ok; `nlink` 2 |
| `chmod 755` + exec | **mode stays 644**, exec gives EACCES | ok | ok |
| exec bits after import | **3 `mode change 100755 => 100644`** in `git diff` | none | none |
| `git status` right after fork + mount | (mode changes) | clean | clean |
| mtime preserved on import | **no**: import time, 1 s resolution | ok, to the nanosecond | ok, to the nanosecond |
| `utimensat` with nanoseconds | **ignored** | ok | ok |
| `ftruncate` + shared `mmap` write | **fails**: `fstat` reports 0, SIGBUS | ok | ok |
| `mmap` read | ok | ok | ok |
| `rename` over an existing file | ok after the rename fix | ok | ok |
| `O_APPEND` | ok | ok | ok |
| `fs.watch` on a write through the same mount | ok | ok | ok |
| `fs.watch` on a write by another process (`avfs write` into the vault) | not tested | **not seen**: see [watchers](#file-watchers) | **not seen** |
| `git add` + `git commit` inside the mount | ok after the rename fix | ok | ok |
| 6 MiB file read (`cat`) | 0.18 s (ext4 0.009 s) | 0.016 s (ext4 0.009 s) | 0.017 s (ext4 0.011 s) |
| `npm ci` inside the mount | **fails** after 74 s (EPERM on `symlink`), leaving the fork broken | ok, 6.8 s (ext4 3.1 s\*); build afterwards 1.9 s | ok, 9.4 s (ext4 5.2 s\*); build afterwards 2.7 s |
| cold `cargo check` with an empty `target/` inside the mount | **fails** in about 1 s (`ld` SIGBUS) | ok, 21.0 s (ext4 about 18.5 s) | ok, 19.3 s (ext4 24.9 s in setup) |
| full `cargo build` (codegen, archives, linking) with `target/` inside the mount | not possible | ok, 19.5 s (ext4 19.3 s) | ok, 19.9 s (ext4 20.8 s) |
| cold `cargo check` with `mount --scratch target` | n/a | ok, 17.7 s; `git status` clean | ok, 20.0 s; `git status` clean |
| 1 / 4 / 8 agents unpacking 1553 entries at once, each in its own fork | not tested | 0.45 / 0.45 / 0.56 s (ext4 dirs: 0.05 / 0.04 / 0.05 s) | 0.32 / 0.28 / 0.46 s (ext4 dirs: 0.04 / 0.04 / 0.09 s) |

Beyond these probes, `tests/fuse_test.rs` runs the same kinds of checks against real mounts in
CI, including stress tests: eight workers creating, renaming and unlinking in shared directories,
and four git repositories committing, branching and running `git fsck` under a concurrent
writer, on 1-thread and 4-thread mounts. A [pjdfstest](https://github.com/pjd/pjdfstest) subset
was also run as a regular user, on an avfs mount (1 and 4 threads) and on ext4: `chmod`, `link`,
`mkdir`, `open`, `rename`, `rmdir`, `symlink`, `truncate`, `ftruncate`, `unlink`, `utimensat`
and `posix_fallocate`, about 7000 assertions. Many assertions need root, so both filesystems
fail some (ext4: 4552 of 7003). The mount fails no assertion that ext4 passes. The only
difference in the counts is `rename/22.t`, which pjdfstest gates on a config check and runs
with 1 assertion on avfs against 30 on ext4. `open/25.t`, which creates a file over 2 GiB, now
passes while the file is open, but such a file still cannot be saved into the vault: the
SQLite blob limit is 2 GiB, and the failed save is logged.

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
   bounded. Metadata changes are grouped into transactions committed on `fsync` and otherwise
   every 5 ms (20 ms since the third run, with files up to 128 KiB buffered in memory).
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

- **Small-file write throughput.** The mount is still several times slower than ext4 for
  bursts of file creates (0.32 s against 0.04 s for 1553 files), and about 1.8 times slower for
  `npm ci`. Every create is a few SQLite statements on the vault's single writer connection, so
  more request threads do not help (see [threads](#one-or-four-request-threads)).
- **Rust incremental rebuilds with `target/` inside the mount** cost about 0.2 s more than
  overlay. Use `--scratch target` or a `CARGO_TARGET_DIR` on local disk for agents that compile
  in a tight loop.
- **`rg -uu` over all of `node_modules`** is many times slower than ext4, and about 2 times
  slower than overlay. `--threads 4` narrows the gap with overlay.
- **Files are limited to 2 GiB.** This is the SQLite blob limit.
- **Not implemented:** extended attributes, device nodes and inotify events for out-of-band vault
  changes.
- **`vault fork` copies the vault file.** Copying is cheap, because the file holds metadata
  only (1–5 MiB here), but there is no CoW clone on ext4.

### Correction: npm ci baseline

The `npm_ci_in_mount` probe compares `npm ci` inside the mount with `npm ci` in the base
checkout on ext4. Until this correction the script timed the ext4 side together with a `cp -a`
backup of `node_modules`, which made up about 20% of the ext4 time. The mount side timed only
`npm ci`. So every ext4 figure marked \* above is too high, and the ratios built on it (2.2 and
1.8) are too low. The probe files record only the two totals, not the copy and the install
separately, so those ratios cannot be recomputed from the raw data.

An independent verification re-measured against a clean ext4 `npm ci`: 4.06 s inside the
mount against 2.15 s on ext4, **1.89×**. The script now makes the backup copy outside the timer,
so future runs record `npm ci` alone on both sides.

## Where agentvfs wins and loses

| agent type | verdict |
|---|---|
| **Edit-only / review** (read, `rg`, edit, `git diff`/`commit`, no installs or builds) | **agentvfs fits well.** Create time is about 30 ms and disk about 1–8 MiB per agent. Isolation is full, `.git` included, unlike worktrees, and checkpoints and rollback come on top. Ignore-respecting `rg` and `git` stay under 50 ms. |
| **JS/TS build and test** (`npm run build`/`test`, occasional `npm ci`) | **agentvfs fits well now.** Ready in one build's time (2.0 s in the second run, against 4.1 s for a worktree with a shared npm cache), at 7–8 MiB instead of 265 MiB. Builds run at about overlay speed. `npm ci` inside the mount works, at about 1.9 times ext4. |
| **Rust, few builds** (verify a change, run tests once or twice) | **agentvfs with the warm `target/` in the base vault (`avfs-full`).** Ready in about 0.3 s and 1.6 MiB per agent, against about 2.7–2.9 s for a worktree with a shared target. |
| **Rust, tight edit-compile loop** | **agentvfs for the sources, `target/` on local disk.** Use `--scratch target` (private, cold), or a shared warm `CARGO_TARGET_DIR` (the `avfs` row: ready in 2.1–2.5 s, 1.2–1.3 s per rebuild, ~1 MiB per agent). Worktree + shared target is still the fastest per rebuild (0.7–0.8 s). A shared target serialises concurrent cargo runs in every method. |
| **Many files written per step** (code generators, large installs) | Works, but the mount is several times slower than ext4 on bursts of small-file creates. If that dominates, prefer a worktree or overlay. |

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
  different day. The "agent-ready" rows come from the second run, earlier on the same day as
  the third, with ripgrep 15.1.0 instead of 14.1.1 and Rust repo commit `f8bacf2` instead of
  `c31a88f`.
- The machine was shared with other work. During the third run the load average was 16–23 on
  24 hardware threads, which slowed every method; ratios within a run are more reliable than
  seconds across runs.

## Reproduce

```bash
cargo build --release
RG=$(command -v rg) ./scripts/bench-agents-vs-worktrees.sh \
  --js ../console-tokenshore-dev \
  --rs ../api-tokenshore-dev \
  --rs-sibling ../../tokenshore/tidemill=/path/to/tidemill \
  --avfs target/release/avfs --reps 3 --out bench-results
python3 scripts/bench-agents-vs-worktrees-report.py bench-results/agents-vs-worktrees.csv \
  --before docs/benchmarks/agents-vs-worktrees/agents-vs-worktrees-before.csv \
  --compare agent-ready=docs/benchmarks/agents-vs-worktrees/agents-vs-worktrees-agent-ready.csv
```

For the 4-thread rows, run the script again with `AVFS_THREADS=4` in the environment (the mount
daemon reads it); `--methods wt-shared,avfs,avfs-full,overlay --no-probes` keeps it short.

`--rs-sibling` clones out-of-repo path dependencies next to each checkout. The Rust workspace
used here depends on `../../tokenshore/tidemill/crates/tidemill-work`. Everything is created in
a scratch directory: every FUSE mount is unmounted and the directory is deleted on exit. Peak
extra disk for these two repos is a few GiB (two copies of the 595 MiB Rust target during the
`cp` method, the shared target, and an agentvfs blob store of about 0.8 GiB). The script stops
if free space falls below `--min-free-gb` (default 15).

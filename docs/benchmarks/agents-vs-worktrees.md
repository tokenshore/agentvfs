# agentvfs vs git worktrees: per-agent checkouts on real repos

How expensive is it to give one more parallel coding agent its own checkout of a real,
dependency-heavy repository? This compares agentvfs with the usual alternatives on two
real projects, measured per extra agent.

- Script: [`scripts/bench-agents-vs-worktrees.sh`](../../scripts/bench-agents-vs-worktrees.sh)
  (tables: [`scripts/bench-agents-vs-worktrees-report.py`](../../scripts/bench-agents-vs-worktrees-report.py))
- Raw data: [`agents-vs-worktrees/agents-vs-worktrees.csv`](agents-vs-worktrees/agents-vs-worktrees.csv),
  [`agents-vs-worktrees/avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv),
  [`agents-vs-worktrees/env.txt`](agents-vs-worktrees/env.txt)

## Summary

- **Creating a checkout is not where the methods differ.** Worktree, agentvfs fork-and-mount and
  fuse-overlayfs all take 20–50 ms; `cp -a` takes 0.2–0.3 s. The real cost is getting dependencies
  and build state into the new checkout.
- **agentvfs is cheap on disk.** A JS agent costs about 10 MiB instead of about 265 MiB of
  `node_modules`, because the fork shares the base vault's dependencies. It also gives full
  isolation, `.git` included.
- **agentvfs cannot host a real install or build tree today.** It has no symlinks, so
  `node_modules/.bin` is empty and `npm ci` fails. It has no exec bits, so it cannot host Cargo
  `target/`. Shared `mmap` is broken, so linkers crash. The JS build runs only when the CLI is
  called by its path, and then it is about 4–5× slower. Reading large files is slow, so `rg -uu`
  over dependencies is about 100× slower.
- **fuse-overlayfs over a warm checkout matches agentvfs on create time and disk.** It keeps POSIX
  semantics and build speed: a Rust agent is ready in 0.3 s and a JS agent in 2 s. On Linux it is
  the strongest option measured here.
- **For build-heavy agents, worktree + shared caches is the practical baseline.** Use a shared npm
  cache and a shared `CARGO_TARGET_DIR` or sccache. Note that worktrees share git refs between
  agents: a branch created by A is visible to B.
- **Copy-on-write snapshots (reflink / clonefile) were not measured.** See
  [the CoW gap](#copy-on-write-snapshots-not-measured).

## Setup

| | |
|---|---|
| Machine | 12th Gen Intel i9-12950HX (24 threads), 62 GiB RAM |
| OS / FS | Linux 7.0.0-44-generic, ext4 (`rw,relatime`) root; all work on that ext4 |
| Tools | git 2.53.0, node v26.7.0 / npm 11.19.0, rustc/cargo 1.97.1, ripgrep 15.1.0, fuse-overlayfs 1.13-dev, fusermount3 3.18.2 |
| agentvfs | `e085295` (0.1.8) + the rename fix below, `--release --features fuse`, SQLite backend, `--shared-blob` |
| Not installed | sccache, hyperfine (timing is `date +%s.%N` around each command) |
| JS repo | `console-tokenshore-dev`: Astro 7 + Tailwind 4, npm, 57 tracked files, `node_modules` 263 MiB / 13.8k files |
| Rust repo | `api-tokenshore-dev`: 11-crate workspace, 164 tracked files; check target `cargo check -p ts-store` (sqlx, proc macros, build scripts; ~19 s cold, 595 MiB `target/`). The edit lands in `ts-core`, which `ts-store` depends on. |

Each case was run 3 times. Cells show the median, with min–max when the spread is 10% or more.
Both repos were cloned into a scratch directory with `git clone --no-hardlinks`. The source repos
were never touched.

### Methods

| id | what one extra agent gets |
|---|---|
| `wt-cold` | `git worktree add`, then a cold dependency install. JS: `npm ci` with an empty per-agent npm cache (network). Rust: a fresh per-agent `target/`. |
| `wt-shared` | `git worktree add` + shared caches. JS: `npm ci --prefer-offline` from one warm shared npm cache. Rust: one warm shared `CARGO_TARGET_DIR`. `CARGO_HOME` is the user default and shared in every method. |
| `wt-sparse` | Like `wt-shared`, but the worktree uses cone sparse-checkout (`crates/ts-store crates/ts-core migrations`). Rust only: the JS build needs every tracked file. |
| `avfs` | The recommended agentvfs pattern. The warm checkout is imported once into a `--shared-blob` base vault. Each agent then runs `avfs vault fork base agent-N` and `avfs mount agent-N <dir>`. JS: the vault includes `node_modules` and the build calls the CLI by path (see bugs). Rust: the vault holds the sources only, and `CARGO_TARGET_DIR` is the shared warm target outside the mount, because `target/` cannot live inside the mount. |
| `overlay` | Rootless `fuse-overlayfs` with `lowerdir` set to the warm base checkout (sources plus `node_modules` or `target/`) and a per-agent upper dir. It worked without root on this machine. |
| `cp` | `cp -a` of the warm base checkout, including `node_modules` or `target/`. This is the upper bound on disk. |

### Metrics

- **create**: time to make agent A's checkout. For avfs this covers both fork and mount, up to the
  point where `mountpoint` reports the mount.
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
    - avfs: the fork's `.avfs` file plus its WAL and SHM files;
    - overlay: the upper and work dirs.
  - The change in `df` across creating agents A and B and building A. This number is noisy:
    other processes were writing to the same filesystem.
  - Shared caches are reported once, in the setup table.
- **isolation**: whether a file written in A shows up in B, and whether a branch created in A
  shows up in B.

## Results

### One-off setup (shared by all agents)

| | JS | Rust |
|---|---|---|
| Base cold install / build | `npm ci` (empty cache, network) 3.6 s; `astro build` 2.1 s | `cargo check -p ts-store`, cold target 18.5 s, no-op 0.14 s |
| Shared caches | npm cache 69 MiB; base `node_modules` 263 MiB | warm target 595 MiB |
| agentvfs base import | 6.7 s → vault metadata 5.7 MiB + blob store 222 MiB | 1.4 s (sources only) → 0.6 MiB + ~5 MiB of blobs |

### JS (Astro, npm): time per extra agent, in seconds

| method | create | install | first build | ready¹ | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.020 | 3.86 (3.32–4.45) | 1.74 | **5.6** | 1.50 (1.19–1.52) | 0.011 | 0.027 | 0.011 | 0.008 |
| wt-shared | 0.018 | 2.33 | 1.50 | **3.8** | 1.27 | 0.011 | 0.027 | 0.010 | 0.007 |
| avfs | 0.040 (0.031–0.072) | 0 | 7.11² | **7.2** | 6.22 (6.01–6.79) | 0.029 | 2.93 (2.66–3.47) | 0.032 | 0.015 |
| overlay | 0.018 | 0 | 2.02 | **2.0** | 1.70 | 0.012 | 0.260 (0.25–0.47) | 0.013 | 0.007 |
| cp | 0.327 | 0 | 1.48 | **1.8** | 1.62 | 0.011 | 0.027 | 0.010 | 0.007 |

¹ ready = create + install + first build.
² Run as `node node_modules/astro/bin/astro.mjs build`, because `npm run build` fails in an avfs
mount (bug 2).

### JS: disk per extra agent (MiB)

| method | checkout | after install + build | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 0.7 | 334 (263 `node_modules` + 69 private npm cache) | 335 |
| wt-shared | 0.7 | 265 | 266 |
| avfs | 5.8 | 9.8 (+ ~1.6 MiB of new blobs per agent in the shared blob store) | 17 |
| overlay | 0.0 | 2.1 | 2 |
| cp | 267 | 267 | 533 |

### Rust (cargo workspace): time per extra agent, in seconds

| method | create | first `cargo check` | ready | edit + rebuild | `rg` | `rg -uu` | `git status` | `git diff` |
|---|---|---|---|---|---|---|---|---|
| wt-cold | 0.031 | 18.7 (17.5–20.8) | **18.8** | 0.70 | 0.012 | 0.010 | 0.014 | 0.008 |
| wt-shared | 0.038 | 2.82 (2.56–3.08) | **2.9** | 0.78 | 0.013 | 0.010 | 0.018 | 0.008 |
| wt-sparse | 0.025 | 2.98 (2.73–3.09) | **3.0** | 0.74 (0.61–0.84) | 0.010 | 0.010 | 0.013 | 0.011 |
| avfs³ | 0.052 (0.048–0.279) | 2.21 (2.18–2.56) | **2.3** | 1.36 (1.26–1.44) | 0.066 | 0.201 (0.19–0.32) | 0.089 | 0.023 |
| overlay | 0.019 | 0.26 (0.22–0.26) | **0.3** | 2.59 (2.54–2.85) | 0.018 | 0.081 | 0.024 | 0.010 |
| cp | 0.229 (0.22–0.29) | 0.16 (0.14–0.17) | **0.4** | 2.54 (2.32–2.82) | 0.012 | 0.015 | 0.018 | 0.007 |

³ With `CARGO_TARGET_DIR` set to the shared warm target on ext4, outside the mount. With
`target/` inside the mount, `cargo check` fails within about 1 s (bugs 4 and 6).

Workspace crates are always rechecked in a new checkout, because the source mtimes are new. That
explains why `wt-shared`, `wt-sparse` and `avfs` land around 2–3 s instead of 0.2 s. `overlay`
and `cp` keep the base's mtimes and its warm `target/`, so their first check is a no-op.

Edit + rebuild is slower in `overlay` and `cp` (about 2.5 s against about 0.7 s). This is
reproducible, but we did not investigate it. Our guess is that the incremental-compilation state
inherited from the base checkout's path is partly invalidated.

### Rust: disk per extra agent (MiB)

| method | checkout | after `cargo check` | Δ`df`, agents A+B |
|---|---|---|---|
| wt-cold | 2.7 | 598 (private `target/`) | 601 |
| wt-shared | 2.7 | 2.7 (+ growth of the shared target) | 6 (5.5–35) |
| wt-sparse | 0.9 | 0.8 | 1.8 |
| avfs | 0.7 | 0.7 | 1.4 |
| overlay | 0.0 | 0.0 | 0.1 |
| cp | 604 | 604 | 1208 |

### Isolation (both repos)

| method | A's new file visible in B | A's new branch visible in B |
|---|---|---|
| wt-cold / wt-shared / wt-sparse | no | **yes**: worktrees share `.git` (refs, stash, config, hooks), and two agents cannot check out the same branch |
| avfs | no | no (every fork has its own copy of `.git`) |
| overlay | no | no (`.git` writes go to the agent's upper dir) |
| cp | no | no |

Shared caches have their own coupling. A shared `CARGO_TARGET_DIR` serialises concurrent
`cargo` runs on its lock. A shared npm cache is safe for concurrent use. Every agentvfs fork
writes its new content to the same `blobs.avfs` SQLite database. That is a single writer, and
this benchmark ran agents one at a time, so it did not measure the contention.

## agentvfs correctness probes

Each probe ran inside a fresh fork of the JS base vault, or of the Rust one for the last two
rows. The full list is in [`avfs-probes.csv`](agents-vs-worktrees/avfs-probes.csv).

| probe | result |
|---|---|
| `node_modules/.bin` after import | **0 of 18 entries**: import skips symlinks silently |
| `npm run build` | **fails**: `astro: not found` |
| `ln -s` / `ln` | **EPERM**: no `symlink`, `readlink` or `link` operations |
| `chmod 755` + exec | **chmod reports success, but the mode stays 644**, and exec fails with EACCES |
| exec bits after import | **git shows 3 `mode change 100755 => 100644`** entries straight after fork + mount |
| mtime preserved on import | **no**: set to the import time, with 1 s resolution |
| `ftruncate` + shared `mmap` write | **fails**: `fstat` still reports size 0 after `ftruncate`, and linkers hit SIGBUS |
| `mmap` read | ok |
| `rename` over an existing file | **failed with EEXIST before this branch**; ok after the fix (bug 1) |
| `O_APPEND` | ok |
| `fs.watch` (inotify) on a write through the same mount | ok |
| `git add` + `git commit` inside the mount | **failed before this branch** (`unable to write new index file`); ok after the fix |
| 6 MiB file read (`cat`) | 0.18 s against 0.009 s on ext4 |
| `npm ci` inside the mount | **fails** after 74 s, with EPERM on `symlink(node_modules/.bin/*)`. It deletes the inherited `node_modules` first, which leaves the fork broken |
| `npm ci --no-bin-links` inside the mount | ok, 9.6 s (2.3 s on ext4) |
| `cargo check` with `target/` inside the mount | **fails** in about 1 s: `ld terminated with signal 7 [Bus error]` while linking build scripts |

## Bugs found in agentvfs

1. **Fixed on this branch: `rename(2)` onto an existing path failed with EEXIST.** The FUSE
   `rename` called `FileSystem::move_entry`, which has `mv` semantics: it refuses an existing file
   and moves *into* an existing directory. Git's lockfile protocol (`index.lock` → `index`,
   `config.lock` → `config`), editors' atomic saves and package managers all rename over existing
   files. As a result, `git commit` and `git config` failed inside a mount, and `git status`
   could not refresh the index.
   - The fix adds `FileSystem::rename_replace` with rename(2) rules. A file replaces a file and a
     directory replaces an empty directory; a file over a directory gives EISDIR, a directory
     over a file gives ENOTDIR, and a directory over a non-empty directory gives ENOTEMPTY.
   - The FUSE `rename` now honours `RENAME_NOREPLACE` and rejects `RENAME_EXCHANGE`.
   - Unit tests are in `src/fs/ops.rs`.
   - The replace is two SQLite transactions (unlink, then move), not one atomic step.
2. **No symlinks.** The FUSE layer implements neither `symlink` nor `readlink`, and
   `avfs import -r` silently skips symlinks. `node_modules/.bin`, pnpm's whole layout, and
   symlinked configs in monorepos all disappear. Installs then fail with EPERM: npm only works
   with `--no-bin-links`, and every `npm run <script>` that calls a dependency's CLI breaks.
3. **No hardlinks.** `link` is not implemented, so `ln` gets EPERM. pnpm's store and Cargo
   fall back to copying, but a tool that calls `link(2)` with no fallback fails.
4. **No file modes.** `entry_to_attr` hard-codes 0644 for files and 0755 for directories, and
   `setattr` drops `mode` while still reporting success.
   - Executables lose their exec bit on import.
   - `git status` and `git diff` show mode changes on every executable file as soon as the fork
     is mounted, so an agent that runs `git add -A` commits them.
   - Build scripts and hooks cannot be executed from the mount.
5. **mtimes are not preserved, and have 1 s resolution.** Import stamps the import time, and
   `utimens` (via `setattr` atime/mtime) is ignored. This invalidates make, Cargo and tsc
   incremental state that was carried along. It can also hide edits made within the same second.
6. **`getattr`/`setattr` ignore the size of an open, dirty write buffer.** After `ftruncate(fd,
   8192)`, `fstat` still reports the stored size (0). A shared `mmap` past that size gives
   SIGBUS, which is what kills `ld`/`rust-lld` when `target/` is inside the mount. The fix is
   small: report `buffer.len()` when the path has a dirty open handle. It is not applied here,
   because bug 4 would still block Cargo.
7. **Reading is O(file size) per `read()` call.** `read` calls `fs.read_file(path)` and slices out
   the requested chunk, so a sequential read of an n-byte file costs O(n²/128 KiB). The effect is
   about 20× on a 6 MiB file and 100× for `rg -uu` over `node_modules`, and it is the main reason
   the JS build is 4–5× slower. Possible fixes are to cache the blob per open handle, or to read
   ranges with SQLite's incremental blob I/O.
8. **Writes buffer the whole file in memory** until `flush`/`release`, then rewrite it in full.
   This is fine for source edits. It is costly for large build outputs, and readers through
   another handle see stale data until then.
9. **The shared blob store is not reclaimed when a fork is deleted.** `blobs.avfs` grew about
   1.6 MiB for each JS agent that was built and deleted, until `avfs gc` runs. Every fork also
   writes through the one store, a single SQLite writer.
10. **Import has no exclude option.** The script imports top-level entries one by one to skip
    `target/`. Import is also not incremental, so refreshing the base vault means a full
    re-import, which takes 6.7 s for this JS repo.
11. **`avfs mount` without `--foreground` blocks forever** (`std::thread::park()`) instead of
    daemonising. Callers have to run it in the background themselves, and it **keeps running
    after `fusermount3 -u`**: the parked process never notices the unmount. A first version of
    the script leaked one `avfs mount` process per agent. The script now records each pid and
    kills it after unmounting.

## Where agentvfs wins and loses

| agent type | verdict |
|---|---|
| **Edit-only / review** (read, `rg`, edit, `git diff`/`commit`, no installs or builds) | **agentvfs is a good fit**, given the rename fix. Create time is about 40 ms, disk is about 1–10 MiB per agent, and isolation is full, `.git` included, unlike worktrees. Checkpoints and rollback come on top. Ignore-respecting `rg` and `git` stay under 100 ms. Avoid searches that walk dependencies. fuse-overlayfs is as cheap and has none of the semantic gaps, so on Linux the reason to choose agentvfs is its runtime features (checkpoints, change summaries, proxy policy, audit), not cost. |
| **Build-light** (runs an existing build or tests, does not install) | **Works with workarounds, and slowly.** Call CLIs by path rather than through `node_modules/.bin`. Keep `target/` and other heavy outputs outside the mount. Expect builds 4–5× slower than ext4 and more expensive large-file reads. |
| **Build-heavy** (installs dependencies, compiles, links) | **agentvfs loses.** `npm ci` and in-mount `cargo` fail outright (bugs 2, 4 and 6). Use a worktree plus shared caches (npm cache, shared `CARGO_TARGET_DIR` or sccache). If dependency state should be inherited ready-made, use fuse-overlayfs over a warm checkout: 0.3 s to a ready Rust agent, 2 s for JS, a few MiB of disk. `cp -a` is the simple, fully isolated fallback when disk is not a concern. |

What would change the picture is fixing bugs 2, 4, 5, 6 and 7: symlinks, modes, mtimes, size
reporting while a file is open, and ranged reads. Those are the gaps between agentvfs and a POSIX
filesystem that real toolchains notice. With them closed, agentvfs would keep the overlay-like
create and disk costs and add checkpoints and isolated git state.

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
- `wt-cold` npm installs used the network, and the timings vary with it (3.3–4.5 s). All other
  JS installs were offline from the warm shared cache.
- Methods ran sequentially, in the order listed, in one process. The shared Rust target got
  slightly warmer as runs went on. Page cache was warm for every method.
- Δ`df` is affected by other processes writing to the same filesystem during the run (see the
  occasional 35 MiB outlier). Prefer the `du` columns.
- One agent was active at a time. Concurrency effects were not measured: Cargo target lock
  contention, and agentvfs's single blob-store writer.
- The agentvfs numbers include the rename fix from this branch. Before the fix, timings were
  within noise, but git could not write its index inside the mount. See
  [`avfs-probes-before-rename-fix.csv`](agents-vs-worktrees/avfs-probes-before-rename-fix.csv).

## Reproduce

```bash
cargo build --release --features fuse
RG=$(command -v rg) ./scripts/bench-agents-vs-worktrees.sh \
  --js ../console-tokenshore-dev \
  --rs ../api-tokenshore-dev \
  --rs-sibling ../../tokenshore/tidemill=/path/to/tidemill \
  --avfs target/release/avfs --reps 3 --out bench-results
python3 scripts/bench-agents-vs-worktrees-report.py bench-results/agents-vs-worktrees.csv
```

`--rs-sibling` clones out-of-repo path dependencies next to each checkout. The Rust workspace
used here depends on `../../tokenshore/tidemill/crates/tidemill-work`. Everything is created in
a scratch directory: every FUSE mount is unmounted and the directory is deleted on exit. Peak
extra disk for these two repos was about 3 GiB. The script stops if free space falls below
`--min-free-gb` (default 15).

# agentvfs

<p align="center"><strong>Workspace runtime and execution boundary for AI agents</strong></p>

<p align="center">
  <a href="https://crates.io/crates/agentvfs"><img src="https://img.shields.io/crates/v/agentvfs.svg" alt="Crates.io"></a>
  <a href="https://docs.neullabs.com/agentvfs"><img src="https://img.shields.io/badge/docs-neullabs.com-blue.svg" alt="Documentation"></a>
  <a href="https://opensource.org/licenses/MIT"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT"></a>
  <a href="https://crates.io/crates/agentvfs"><img src="https://img.shields.io/crates/d/agentvfs.svg" alt="Downloads"></a>
</p>

<p align="center">
  <a href="https://agentvfs.neullabs.com">Website</a> ·
  <a href="https://docs.neullabs.com/agentvfs">Documentation</a> ·
  <a href="https://github.com/tokenshore/agentvfs">GitHub</a>
</p>

---

## Why agentvfs?

Building autonomous agents means giving them shell access. The naive
choices all have a known pain point:

- **Docker bind-mounts** — Docker [moby/moby #1820](https://github.com/moby/moby/issues/1820) and follow-ups make cross-platform bind-mounts fragile on macOS hosts; containerised agents inherit Docker's daemon, cgroup, and network stack overhead
- **Syscall tracing (bubblewrap/firejail)** — strong isolation, but tools that read their own `/proc` or query `uname` break; agents that need to call the host compiler fail mysteriously
- **Per-tool sandboxing (Anthropic, OpenAI)** — works until you need two tools to share state, or until you need to roll back
- **Pyfilesystem2 / go-cloud** — VFS libraries, not execution boundaries; you still have to build the proxy yourself

agentvfs gives you a **single proxy surface** (`avfs proxy exec -- cmd`)
that handles checkpoints, isolation, timeouts, and change tracking
without the syscall-level complexity or the daemon overhead.

| Feature | agentvfs | Docker bind-mount | bubblewrap | pyfilesystem2 | E2B / Fly sandboxes |
|---|---|---|---|---|---|
| Cold start | ~5ms (fork) | ~500ms | ~50ms | in-process | 1-3s (network) |
| Checkpoint / rollback | ✅ first-class | ❌ (manual layers) | ❌ | ❌ | ❌ |
| Network-free | ✅ | ❌ | ✅ | ✅ | ❌ |
| Standard tooling works | ✅ | ✅ | ⚠️ | ❌ | ✅ |
| Designed for agent loops | ✅ | ⚠️ | ❌ | ❌ | ✅ |
| Open source | ✅ MIT | ✅ Apache | ✅ | ✅ | ❌ |

## What You Get

For **agent developers** and **architects** building autonomous systems:

| Capability | What It Means |
|------------|---------------|
| **Isolated Workspaces** | Agents operate in contained vaults, not your host filesystem |
| **Instant Forks** | Spin up cheap task workspaces in milliseconds |
| **Rollback Points** | Checkpoint before risky operations, restore if needed |
| **Proxy Boundary** | Single execution surface with policy control and change tracking |
| **Standard Tooling** | Mount workspaces as real directories—`git`, `cargo`, `npm` just work |
| **Structured Output** | JSON responses designed for agent integration |

The proxy boundary mediates between your agent and the workspace:

```text
agent → proxy boundary → mounted forked workspace → cli tools
```

It governs what commands run, creates checkpoints, and reports filesystem deltas back to your agent.

## Quick Start

### Install

**With cargo:**
```bash
cargo install agentvfs
```
`avfs mount` is included by default on Linux and macOS. Mounting needs `fusermount3` (the
`fuse3` package) on Linux or macFUSE on macOS; no libfuse headers are needed to build. Use
`--no-default-features` to build without mount support.

**With npm:**
```bash
npm install -g agentvfs-cli
```

**With pip:**
```bash
pip install agentvfs-cli
```
The pip wrapper auto-fetches the matching native binary on first invocation
and caches it under `~/.cache/agentvfs/<version>/`. See
[packaging/pypi/README.md](packaging/pypi/README.md#native-binary-resolution)
for resolution order, the `AGENTVFS_BIN` override, and offline-install notes.

### Basic Usage

```bash
# Create a workspace vault
avfs vault create myproject

# Add files
avfs mkdir /src
avfs write /src/main.py "print('hello')"

# Fork for a task
avfs vault fork myproject task-001 --use

# Checkpoint before risky work
avfs checkpoint save before-refactor

# Run commands via proxy (recommended for agents)
avfs proxy exec -- python /src/main.py
```

### Agent Integration (Python)

```python
from agentvfs import AVFS

avfs = AVFS("agent-workspace")

# Create isolated workspace
avfs.create_vault("agent-workspace")
avfs.fork_vault("agent-workspace", "task-001")

# Checkpoint, execute, get structured result
avfs.checkpoint_save("pre-change")
result = avfs.proxy_exec("cargo", "test")
# result contains: stdout, stderr, exit_code, changed_files
```

See the [full documentation](https://docs.neullabs.com/agentvfs) for more integration patterns.

## Per-Agent Checkouts

A mounted fork is a full working copy that development tools accept: symlinks
(`node_modules/.bin`), hard links, exec bits, nanosecond timestamps, `mmap`, `rename` over
existing files, FIFOs and sockets. `git`, `npm ci`, `npm run`, `cargo build` with `target/` inside
the mount and editors' atomic saves all work. Each agent gets its own `.git`, unlike worktrees.
`npm ci` inside the mount takes about 1.9 times as long as on ext4 (corrected figure: earlier
benchmark runs reported 1.8 times against an inflated ext4 baseline; see the benchmark page).

```bash
# once per repo: a warm base vault (sources + installed dependencies; modes, mtimes, links kept)
avfs vault create --shared-blob app-base
avfs --vault app-base import -r --gitignore --include node_modules ~/src/app /

# per agent: fork (milliseconds, a few MiB) and mount (returns when ready)
avfs vault fork app-base agent-7
avfs mount --scratch node_modules/.cache agent-7 ~/agents/agent-7
cd ~/agents/agent-7 && npm run build && git switch -c agent-7/fix

# checkpoint before a risky step, roll back if it goes wrong
avfs --vault agent-7 checkpoint save before-upgrade
avfs --vault agent-7 checkpoint restore before-upgrade

# done
avfs unmount ~/agents/agent-7 && avfs vault delete -y agent-7
```

Refresh the base later with the same `import` plus `--delete`; unchanged files are skipped.
`--scratch PATH` keeps build output and caches (`target`, `.next`, `node_modules/.cache`) on local
disk outside the versioned store. File watchers see every change made through the mount; changes
written to the vault by other processes need a polling watcher. See the
[mount reference](docs/commands.md#mount---mount-vault-as-real-directory).

**Limitations.** Not supported in the mount: extended attributes (`getxattr`/`setxattr` fail
with `ENOTSUP`), `renameat2` with `RENAME_EXCHANGE` or `RENAME_WHITEOUT` (`EINVAL`;
`RENAME_NOREPLACE` works), device nodes, ACLs, and file locks beyond the kernel's local ones.
A vault has one writable mount at a time: `avfs mount` refuses a second mount of a mounted vault
unless it is `--read-only` (or `--allow-shared`, which is unsafe for two writers), and `avfs
vault delete` refuses while the vault is mounted. Fork the vault to give another agent its own
copy.

## How It Works

1. **Agent requests a command** → `avfs proxy exec -- cargo build`
2. **Proxy checks policy** → Is this command allowed?
3. **Checkpoint created** → Automatic rollback point if configured
4. **Workspace mounted** → FUSE exposes the vault as a real directory
5. **Command executes** → Standard tools run normally, with configurable timeouts
6. **Result returned** → stdout, stderr, exit code, and changed files list

This is a **top-level command boundary**—cheap, practical, and designed for agent orchestration rather than syscall-level tracing.

## Production Features

- **Atomic transactions** — SQLite backend uses `BEGIN IMMEDIATE` for all filesystem mutations, eliminating race conditions during concurrent access
- **Execution timeouts** — Proxy commands support millisecond-level timeouts with automatic SIGKILL escalation
- **Mount session state machine** — Explicit mount/unmount lifecycle with double-unmount protection and automatic cleanup on drop
- **Backend deduplication** — Weak-reference cache ensures only one backend handle per vault, preventing resource leaks
- **Open file state tracking** — FUSE file handles track `Open → Dirty → Persisting → Flushed` states to eliminate persist races

## Commands

| Category | Commands |
|----------|----------|
| **Files** | `ls`, `cat`, `write`, `cp`, `mv`, `rm`, `tree`, `mkdir` |
| **Search** | `grep`, `find`, `search` |
| **Versioning** | `log`, `checkout`, `revert`, `diff` |
| **Vaults** | `vault create`, `vault list`, `vault use`, `vault fork`, `vault delete` |
| **Rollback** | `checkpoint save`, `checkpoint restore`, `checkpoint list` |
| **Runtime** | `mount`, `unmount`, `status`, `proxy exec` |
| **Maintenance** | `stats`, `audit`, `quota`, `gc`, `prune` |

Run `avfs --help` for the full command reference, or see the [command documentation](https://docs.neullabs.com/agentvfs/reference/commands).

## Benchmarks

See [BENCHMARKS.md](BENCHMARKS.md) for detailed performance data across SQLite, Sled, and LMDB backends—including single-vault throughput, concurrent agent workloads, and multi-vault scale tests.

For a comparison against git worktrees, fuse-overlayfs and `cp -a` on real npm and Cargo projects, see [docs/benchmarks/agents-vs-worktrees.md](docs/benchmarks/agents-vs-worktrees.md). It covers per-agent create time, disk, builds, search and isolation. A JS agent forked from a warm base vault is ready (dependencies installed, first build done) in the time of one build, at about 7–8 MiB, against an `npm ci` plus a build and 265 MiB for a git worktree with a shared npm cache (2.0 s against 4.1 s on a quiet machine). A Rust agent that inherits a warm `target/` is ready in about 0.3 s. Mounts serve requests on one thread by default; `avfs mount --threads N` helps read-heavy agents (see the benchmark page).

Highlights (SQLite on Apple M3 Pro):
- **Reads:** 109 MiB/s (1 KB) → 4.5 GiB/s (1 MB)
- **Writes:** 9.2 MiB/s (1 KB) → 163.6 MiB/s (1 MB)
- **Search:** Sub-millisecond FTS across 100 documents
- **Scale:** ~16,500 ops/sec across 100 independent vaults

## Documentation

Full documentation is available at **[docs.neullabs.com/agentvfs](https://docs.neullabs.com/agentvfs)**

- [Getting Started](https://docs.neullabs.com/agentvfs/getting-started) — Installation and first steps
- [Core Concepts](https://docs.neullabs.com/agentvfs/concepts) — Vaults, forks, checkpoints, mounts
- [Agent Integration](https://docs.neullabs.com/agentvfs/agent-integration) — Building agents with agentvfs
- [Proxy Boundary](https://docs.neullabs.com/agentvfs/proxy-boundary) — Execution model and policy
- [Command Reference](https://docs.neullabs.com/agentvfs/reference/commands) — All CLI commands

## Related projects

agentvfs stands on its own: nothing here requires any other project. It is maintained in the [tokenshore](https://github.com/tokenshore) organization alongside other tools for building software with AI agents.

## License

MIT

## Part of the Neul Labs toolchain

Part of the [Neul Labs](https://www.neullabs.com) agent-infrastructure toolchain:

| Project | Description |
| --- | --- |
| [memorg](https://memorg.neullabs.com) | Give your LLM a memory that actually works. |
| [ormai](https://ormai.neullabs.com) | Give your AI agents database access without the risk — safe text-to-SQL. |
| [mcp-pay](https://mcp-pay.neullabs.com) | Payment awareness layer for MCP (Model Context Protocol). |
| [closegate](https://closegate.neullabs.com) | The policy chokepoint for finance AI agents. |
| [regulus](https://regulus.neullabs.com) | The EU & UK compliance plane for Google ADK. |

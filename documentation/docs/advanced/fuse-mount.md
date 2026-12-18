# FUSE Mount

FUSE mount support exposes a vault or fork as a real directory so normal CLI tools can operate on it.

In the long-term architecture, mounts are not the primary user-facing abstraction. They are the filesystem substrate behind the proxy boundary.

```text
agent -> proxy boundary -> mounted forked workspace -> cli tools
```

## Role in the System

Mounts matter because most developer tools expect:

- a real current working directory
- ordinary file paths
- normal file APIs

That makes FUSE the bridge between agentvfs storage and standard tools such as editors, build systems, and test runners.

## Requirements

FUSE support is in the default build (the `fuse` feature). Mounting needs the system's FUSE
tools: `fusermount3` and `/dev/fuse` on Linux, macFUSE on macOS.

### Linux

```bash
sudo apt-get install fuse3
```

### macOS

```bash
brew install macfuse
```

### Build

```bash
cargo build --release
```

## Mount a Workspace

```bash
mkdir -p /tmp/avfs-mount
avfs mount myproject /tmp/avfs-mount --foreground
```

Read-only mount:

```bash
avfs mount myproject /tmp/avfs-mount --foreground --readonly
```

Unmount:

```bash
avfs unmount /tmp/avfs-mount
```

## Why This Matters for the Proxy Boundary

The proxy boundary should not make the agent manually reason about mount lifecycle. It should:

1. select a vault or fork
2. mount it
3. execute the top-level command
4. summarize the result
5. unmount or keep the session alive

So while `mount` and `unmount` remain useful low-level tools, they should mostly be runtime mechanics behind proxy execution.

## Typical Uses

Use a mount when you need a tool that expects a real filesystem:

- editors
- language servers
- compilers
- test runners
- shell scripts

Example:

```bash
avfs mount myproject-task-1 /tmp/avfs-mount --foreground
cd /tmp/avfs-mount
pytest
```

## Limitations

- no extended attributes: `getxattr`, `setxattr` and `listxattr` fail with `ENOTSUP`
- no `renameat2` with `RENAME_EXCHANGE` or `RENAME_WHITEOUT` (`EINVAL`); plain `rename` and
  `RENAME_NOREPLACE` work
- no device nodes or ACLs
- one writable mount per vault: a second mount of a mounted vault needs `--read-only`, or
  `--allow-shared`, which is unsafe for two writers (each mount caches the vault's inodes in its
  own memory). Fork the vault instead to give another agent a writable copy. `avfs vault
  delete` refuses while the vault is mounted
- no deep execution policy by itself

Symlinks, hard links, permission bits, nanosecond timestamps, FIFOs and Unix sockets are
supported.

The mount layer exposes a workspace. It does not decide whether the top-level command should have been allowed in the first place. That decision belongs to the proxy boundary.

## Related Guides

- [Proxy Boundary](proxy-boundary.md)
- [Agent Integration](agent-integration.md)
- [Architecture](../reference/architecture.md)

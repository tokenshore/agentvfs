# AGENTS.md

agentvfs is a workspace runtime for AI agents: the `avfs` CLI and Rust library store files in versioned vaults and give agents forks, checkpoints and rollback, plus a proxy boundary (`avfs proxy exec`) for running real tools on a mounted workspace.

## Commands

These are the commands CI runs (`.github/workflows/ci.yml`):

```
cargo fmt --all -- --check                              # format check
cargo clippy --all-targets --all-features -- -D warnings # lint (needs FUSE headers, see below)
cargo test --verbose                                     # default features (SQLite backend)
cargo test --features sled-backend --verbose
cargo test --features lmdb-backend --verbose
cargo test --features fuse --verbose                     # Linux only in CI
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo build --release
```

`--all-features` and `--features fuse` need FUSE development headers. On Ubuntu, CI installs them with `sudo apt-get install -y libfuse-dev pkg-config`. Without them, run clippy and tests without the `fuse` feature.

Benchmarks (not in CI): `cargo bench`. Docs site (not in CI): `pip install -r documentation/requirements.txt && mkdocs build -f documentation/mkdocs.yml`.

## Project layout

- `src/main.rs`: the `avfs` binary (clap `Cli` and `Commands`); `src/lib.rs`: the `agentvfs` library
- `src/commands/`: one file per CLI subcommand
- `src/runtime/`: workspace service, forks, checkpoints, proxy execution and the `ExecutionEnvelope` JSON contract
- `src/vault/`: vault config (`~/.avfs`) and vault manager
- `src/storage/`: backends: SQLite (default), sled and LMDB (feature-gated), shared blob store
- `src/fs/`: virtual filesystem operations and path handling
- `src/mount/`: FUSE filesystem (`fuse` feature)
- `src/shell/`: interactive shell (`avfs shell`)
- `src/cache/`: caching layer
- `tests/cli_test.rs`: end-to-end CLI tests using `assert_cmd` with `HOME` set to a temp dir
- `benches/`: criterion benchmarks
- `docs/`: design and command docs; `documentation/`: MkDocs user site
- `packaging/`, `scripts/`, `install.sh`, `release.sh`, `man/`: install and release tooling

## Conventions

- Global flags: `--json` and `--vault <name>`. With `--json`, results are printed to stdout as JSON. Errors are printed as `{"error": <kind>, "message": ...}` (`VfsError::to_json` in `src/error.rs`), on stdout with `--json` and on stderr without it.
- Exit codes: `0` success, `1` avfs error. `exec` and `proxy exec` exit with the wrapped command's own code (`VfsError::ExitStatus`, `normalize_exit_code` in `src/main.rs`).
- `proxy exec --json` returns the versioned `ExecutionEnvelope` (`src/runtime/execution.rs`, documented in `documentation/docs/reference/architecture.md`). Change it deliberately and keep it backward compatible.
- Errors go through `VfsError` (`thiserror`); do not `unwrap()` on user input.
- New behaviour gets a test in `tests/cli_test.rs` or a `#[cfg(test)]` module next to the code. Tests must not touch the real `~/.avfs`: set `HOME` to a temp dir as the existing tests do.
- Feature-gated code (`fuse`, `sled-backend`, `lmdb-backend`) must compile with and without its feature.
- PRs target `main`. `CONTRIBUTING.md` still mentions a `develop` branch and the old `neul-labs` upstream; neither applies.

## What not to touch

- `Cargo.lock`, except when you add or change a dependency on purpose.
- Release and packaging: `release.sh`, `scripts/release.sh`, `.github/workflows/release.yml`, `packaging/` (npm, PyPI, Homebrew, AUR) and version numbers. These need maintainer credentials; release state is tracked in #4.
- README claims, comparison table and benchmark numbers (`README.md`, `BENCHMARKS.md`): open an issue instead.

## Picking work

- Start with issues labelled `agent-ready`: https://github.com/tokenshore/agentvfs/issues?q=is%3Aissue+is%3Aopen+label%3Aagent-ready
- Project board: https://github.com/orgs/tokenshore/projects/1
- Comment on the issue to claim it before you start. One issue per PR, and link the issue in the PR.
- Run `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings` and `cargo test --verbose` before opening a PR.

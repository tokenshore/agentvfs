//! import command - import files from the real filesystem.
//!
//! On SQLite vaults the import is POSIX-faithful and incremental:
//!
//! - file modes, nanosecond mtimes/atimes and ctimes are kept, symlinks are stored as symlinks
//!   (not followed), and hard links within the imported tree stay hard links;
//! - `--exclude` patterns (gitignore syntax) and `--gitignore` skip paths; `--include` forces
//!   paths in again (e.g. `node_modules` for a warm base vault);
//! - re-importing skips files whose size and mtime are unchanged (`--checksum` re-hashes them),
//!   and `--delete` removes vault entries that are gone from the source;
//! - everything is written in large transactions, blobs before the metadata that uses them.

// The fast import path is Unix-only (it reads modes, times and inode numbers); elsewhere the
// legacy path is used and the shared walker types are unused.
#![cfg_attr(not(unix), allow(dead_code))]

#[cfg(unix)]
use std::collections::{HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Args;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Serialize;

use crate::commands::Output;
use crate::error::{Result, VfsError};
use crate::fs::FileSystem;
#[cfg(unix)]
use crate::fs::FileType;
use crate::storage::VaultBackend;
#[cfg(unix)]
use crate::storage::{ImportMeta, SqliteBackend};
use crate::vault::VaultManager;

/// Entries per import transaction.
const BATCH_ENTRIES: usize = 5000;
/// Bytes per import transaction.
const BATCH_BYTES: u64 = 512 << 20;

#[derive(Args)]
pub struct ImportArgs {
    /// Path on real filesystem
    pub real_path: String,

    /// Destination path in virtual filesystem
    pub vfs_path: String,

    /// Recursively import directories
    #[arg(short, long)]
    pub recursive: bool,

    /// Maximum depth for recursive import
    #[arg(long)]
    pub max_depth: Option<usize>,

    /// Skip paths matching this gitignore-style pattern (relative to the source); repeatable,
    /// e.g. --exclude target --exclude '*.log'
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Vec<String>,

    /// Skip what the source tree's .gitignore files (and .git/info/exclude) ignore
    #[arg(long)]
    pub gitignore: bool,

    /// Import paths matching this pattern even if --gitignore would skip them, e.g.
    /// --include node_modules to carry installed dependencies into a warm base vault; repeatable
    #[arg(long, value_name = "PATTERN")]
    pub include: Vec<String>,

    /// Remove vault entries under the destination that are not in the source (mirror)
    #[arg(long)]
    pub delete: bool,

    /// Re-hash files even when size and mtime are unchanged
    #[arg(long)]
    pub checksum: bool,
}

#[derive(Serialize, Default)]
struct ImportOutput {
    vfs_path: String,
    files_imported: usize,
    files_unchanged: usize,
    symlinks: usize,
    hardlinks: usize,
    dirs_created: usize,
    removed: usize,
    excluded: usize,
    total_bytes: u64,
}

pub fn run(args: ImportArgs, output: &Output, vault: Option<String>) -> Result<()> {
    let manager = VaultManager::new()?;
    let backend = match vault {
        Some(name) => manager.open(&name)?,
        None => manager.open_current()?,
    };
    let real_path = Path::new(&args.real_path);
    let metadata = fs::symlink_metadata(real_path).map_err(VfsError::Io)?;
    if metadata.is_dir() && !args.recursive {
        return Err(VfsError::InvalidInput(
            "use -r to import directories recursively".to_string(),
        ));
    }

    #[cfg(unix)]
    let stats = match backend.as_sqlite() {
        Some(db) => import_posix(db, &backend, &args, real_path)?,
        None => import_legacy(&backend, &args, real_path, &metadata)?,
    };
    #[cfg(not(unix))]
    let stats = import_legacy(&backend, &args, real_path, &metadata)?;

    let details = serde_json::json!({
        "source": args.real_path,
        "files": stats.files_imported,
        "unchanged": stats.files_unchanged,
        "dirs": stats.dirs_created,
        "bytes": stats.total_bytes
    });
    let _ = backend.log_operation("import", Some(&args.vfs_path), Some(&details.to_string()));

    if output.is_json() {
        output.print_json(&stats);
    } else {
        let mut parts = vec![format!("{} file(s)", stats.files_imported)];
        if stats.dirs_created > 0 {
            parts.push(format!("{} dir(s)", stats.dirs_created));
        }
        if stats.symlinks > 0 {
            parts.push(format!("{} symlink(s)", stats.symlinks));
        }
        if stats.hardlinks > 0 {
            parts.push(format!("{} hard link(s)", stats.hardlinks));
        }
        let mut line = format!(
            "Imported {} ({} bytes)",
            parts.join(", "),
            stats.total_bytes
        );
        if stats.files_unchanged > 0 {
            line.push_str(&format!("; {} unchanged", stats.files_unchanged));
        }
        if stats.excluded > 0 {
            line.push_str(&format!("; {} excluded", stats.excluded));
        }
        if stats.removed > 0 {
            line.push_str(&format!("; {} removed", stats.removed));
        }
        println!("{line}");
    }
    Ok(())
}

/// One source entry to import.
struct Item {
    abs: PathBuf,
    /// Path relative to the source root ("" for the root itself).
    rel: String,
    meta: fs::Metadata,
}

/// Decides which source paths to import.
struct Filter {
    root: PathBuf,
    exclude: Gitignore,
    include: Gitignore,
    gitignore: bool,
    max_depth: Option<usize>,
}

impl Filter {
    fn new(root: &Path, args: &ImportArgs) -> Result<Self> {
        let build = |patterns: &[String]| -> Result<Gitignore> {
            let mut b = GitignoreBuilder::new(root);
            for p in patterns {
                b.add_line(None, p)
                    .map_err(|e| VfsError::InvalidInput(format!("bad pattern '{p}': {e}")))?;
            }
            b.build()
                .map_err(|e| VfsError::InvalidInput(format!("bad patterns: {e}")))
        };
        Ok(Self {
            root: root.to_path_buf(),
            exclude: build(&args.exclude)?,
            include: build(&args.include)?,
            gitignore: args.gitignore,
            max_depth: args.max_depth,
        })
    }

    /// Walk the tree, returning entries to import (parents before children) and the number
    /// of skipped paths.
    fn walk(&self) -> Result<(Vec<Item>, usize)> {
        let mut items = Vec::new();
        let mut excluded = 0;
        let mut stack: Vec<Gitignore> = Vec::new();
        if self.gitignore {
            let info_exclude = self.root.join(".git/info/exclude");
            if info_exclude.is_file() {
                let mut b = GitignoreBuilder::new(&self.root);
                b.add(info_exclude);
                if let Ok(gi) = b.build() {
                    stack.push(gi);
                }
            }
        }
        self.walk_dir(&self.root, "", 0, &mut stack, &mut items, &mut excluded)?;
        Ok((items, excluded))
    }

    fn walk_dir(
        &self,
        dir: &Path,
        rel: &str,
        depth: usize,
        stack: &mut Vec<Gitignore>,
        items: &mut Vec<Item>,
        excluded: &mut usize,
    ) -> Result<()> {
        if self.max_depth.is_some_and(|max| depth > max) {
            return Ok(());
        }
        let pushed = if self.gitignore && dir.join(".gitignore").is_file() {
            let mut b = GitignoreBuilder::new(dir);
            b.add(dir.join(".gitignore"));
            match b.build() {
                Ok(gi) => {
                    stack.push(gi);
                    true
                }
                Err(_) => false,
            }
        } else {
            false
        };

        let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let abs = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(VfsError::InvalidPath(format!(
                    "non-UTF-8 file name: {}",
                    abs.display()
                )));
            };
            let meta = fs::symlink_metadata(&abs)?;
            let is_dir = meta.is_dir();
            if !self.keep(&abs, is_dir, stack) {
                *excluded += 1;
                continue;
            }
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let ft = meta.file_type();
            if !(ft.is_file() || ft.is_dir() || ft.is_symlink()) {
                // FIFOs, sockets and devices cannot be stored.
                *excluded += 1;
                continue;
            }
            items.push(Item {
                abs: abs.clone(),
                rel: child_rel.clone(),
                meta,
            });
            if is_dir {
                self.walk_dir(&abs, &child_rel, depth + 1, stack, items, excluded)?;
            }
        }
        if pushed {
            stack.pop();
        }
        Ok(())
    }

    fn keep(&self, abs: &Path, is_dir: bool, stack: &[Gitignore]) -> bool {
        if self
            .exclude
            .matched_path_or_any_parents(abs, is_dir)
            .is_ignore()
        {
            return false;
        }
        if self
            .include
            .matched_path_or_any_parents(abs, is_dir)
            .is_ignore()
        {
            return true;
        }
        for gi in stack.iter().rev() {
            let m = gi.matched(abs, is_dir);
            if m.is_ignore() {
                return false;
            }
            if m.is_whitelist() {
                return true;
            }
        }
        true
    }
}

#[cfg(unix)]
fn ns(secs: i64, nsec: i64) -> i64 {
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

#[cfg(unix)]
fn import_meta(meta: &fs::Metadata) -> ImportMeta {
    ImportMeta {
        mode: meta.mode() & 0o7777,
        mtime_ns: ns(meta.mtime(), meta.mtime_nsec()),
        atime_ns: ns(meta.atime(), meta.atime_nsec()),
        ctime_ns: ns(meta.ctime(), meta.ctime_nsec()),
    }
}

/// Split a normalized vault path into components.
#[cfg(unix)]
fn components(vpath: &str) -> Vec<String> {
    vpath
        .split('/')
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .collect()
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

#[cfg(unix)]
struct Importer<'a> {
    db: &'a SqliteBackend,
    args: &'a ImportArgs,
    stats: ImportOutput,
    /// Vault directory ids by vault path.
    dir_ids: HashMap<String, i64>,
    /// First vault entry seen for each multiply-linked source inode.
    links: HashMap<(u64, u64), i64>,
    batch_entries: usize,
    batch_bytes: u64,
    max_file_bytes: Option<u64>,
}

#[cfg(unix)]
impl Importer<'_> {
    fn maybe_commit(&mut self) -> Result<()> {
        if self.batch_entries >= BATCH_ENTRIES || self.batch_bytes >= BATCH_BYTES {
            self.db.import_commit()?;
            self.db.import_begin()?;
            self.batch_entries = 0;
            self.batch_bytes = 0;
        }
        Ok(())
    }

    /// Make sure the vault directory `vpath` exists (creating parents), returning its id.
    fn ensure_dir(&mut self, vpath: &str, meta: Option<&ImportMeta>) -> Result<i64> {
        if let Some(id) = self.dir_ids.get(vpath) {
            return Ok(*id);
        }
        let mut cur = "/".to_string();
        let mut id = 1i64;
        for comp in components(vpath) {
            let next = join(&cur, &comp);
            id = match self.dir_ids.get(&next) {
                Some(id) => *id,
                None => {
                    let existing = self.db.lookup(id, &comp)?;
                    let new_id = match existing {
                        Some(e) if e.is_dir() && (next != vpath || meta.is_none()) => e.id,
                        existing => {
                            let created = !existing.as_ref().is_some_and(|e| e.is_dir());
                            let m = if next == vpath { meta.cloned() } else { None };
                            let m = m.unwrap_or(ImportMeta {
                                mode: 0o755,
                                mtime_ns: crate::storage::now_ns(),
                                atime_ns: crate::storage::now_ns(),
                                ctime_ns: crate::storage::now_ns(),
                            });
                            let new_id = self.db.import_entry(
                                id,
                                &comp,
                                &next,
                                FileType::Directory,
                                None,
                                None,
                                &m,
                            )?;
                            if created {
                                self.stats.dirs_created += 1;
                            }
                            new_id
                        }
                    };
                    self.dir_ids.insert(next.clone(), new_id);
                    new_id
                }
            };
            cur = next;
        }
        Ok(id)
    }

    fn import_item(&mut self, item: &Item, vpath: &str) -> Result<()> {
        let comps = components(vpath);
        let (name, parent_path) = match comps.split_last() {
            Some((name, rest)) => (
                name.clone(),
                if rest.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{}", rest.join("/"))
                },
            ),
            None => {
                return Err(VfsError::InvalidPath("cannot import onto /".to_string()));
            }
        };
        let parent = self.ensure_dir(&parent_path, None)?;
        let meta = import_meta(&item.meta);
        let ft = item.meta.file_type();

        if ft.is_dir() {
            self.ensure_dir(vpath, Some(&meta))?;
            self.batch_entries += 1;
            return Ok(());
        }
        if ft.is_symlink() {
            let target = fs::read_link(&item.abs)?;
            let target = target.to_str().ok_or_else(|| {
                VfsError::InvalidPath(format!("non-UTF-8 symlink target: {}", item.abs.display()))
            })?;
            if let Some(e) = self.db.lookup(parent, &name)? {
                if e.is_symlink() && e.link_target.as_deref() == Some(target) {
                    self.stats.files_unchanged += 1;
                    return Ok(());
                }
            }
            self.db.import_entry(
                parent,
                &name,
                vpath,
                FileType::Symlink,
                None,
                Some(target),
                &meta,
            )?;
            self.stats.symlinks += 1;
            self.batch_entries += 1;
            return Ok(());
        }

        // Regular file.
        let key = (item.meta.dev(), item.meta.ino());
        if item.meta.nlink() > 1 {
            if let Some(&first) = self.links.get(&key) {
                if self.db.import_link(first, parent, &name, vpath)? {
                    self.stats.hardlinks += 1;
                } else {
                    self.stats.files_unchanged += 1;
                }
                self.batch_entries += 1;
                return Ok(());
            }
        }
        let size = item.meta.len();
        if let Some(max) = self.max_file_bytes {
            if size > max {
                return Err(VfsError::QuotaExceeded(format!(
                    "file '{}' ({} bytes) exceeds max_file_size_mb",
                    item.abs.display(),
                    size
                )));
            }
        }
        let existing = self.db.lookup(parent, &name)?;
        let unchanged = !self.args.checksum
            && existing.as_ref().is_some_and(|e| {
                e.is_file()
                    && e.size == size
                    && e.modified_at.timestamp_nanos_opt() == Some(meta.mtime_ns)
                    && e.perm() == meta.mode
            });
        let id = if unchanged {
            self.stats.files_unchanged += 1;
            existing.map(|e| e.id).unwrap_or_default()
        } else {
            let mut file = fs::File::open(&item.abs)?;
            let hash = self.db.store_blob(&mut file, size, None)?;
            let id = self.db.import_entry(
                parent,
                &name,
                vpath,
                FileType::File,
                Some((hash, size)),
                None,
                &meta,
            )?;
            self.stats.files_imported += 1;
            self.stats.total_bytes += size;
            self.batch_bytes += size;
            id
        };
        if item.meta.nlink() > 1 {
            self.links.insert(key, id);
        }
        self.batch_entries += 1;
        Ok(())
    }

    /// With `--delete`: remove vault entries below `dest` that the walk did not produce.
    fn delete_missing(&mut self, dest: &str, seen: &HashSet<String>) -> Result<()> {
        let Some(&dir_id) = self.dir_ids.get(dest) else {
            return Ok(());
        };
        for child in self.db.list_children(dir_id)? {
            let path = join(dest, &child.name);
            if !seen.contains(&path) {
                self.db.import_remove(child.id)?;
                self.stats.removed += 1;
            } else if child.is_dir() {
                self.delete_missing(&path, seen)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn import_posix(
    db: &SqliteBackend,
    backend: &Arc<VaultBackend>,
    args: &ImportArgs,
    real_path: &Path,
) -> Result<ImportOutput> {
    let dest = crate::fs::path::normalize(&args.vfs_path)?;
    let root_meta = fs::symlink_metadata(real_path)?;
    let filter = Filter::new(real_path, args)?;
    let (items, excluded) = if root_meta.is_dir() {
        filter.walk()?
    } else {
        (Vec::new(), 0)
    };

    // Quota: only new bytes count, but checking the total is the conservative choice.
    let total: u64 = items
        .iter()
        .filter(|i| i.meta.is_file())
        .map(|i| i.meta.len())
        .sum::<u64>()
        + if root_meta.is_file() {
            root_meta.len()
        } else {
            0
        };
    let quota = backend.check_quota(total, items.len() as u64)?;
    if !quota.allowed {
        return Err(VfsError::QuotaExceeded(
            quota.reason.unwrap_or_else(|| "quota exceeded".to_string()),
        ));
    }
    let max_file_bytes = backend
        .get_quota("max_file_size_mb")?
        .map(|mb| mb * 1024 * 1024);

    let mut imp = Importer {
        db,
        args,
        stats: ImportOutput {
            vfs_path: args.vfs_path.clone(),
            excluded,
            ..Default::default()
        },
        dir_ids: HashMap::new(),
        links: HashMap::new(),
        batch_entries: 0,
        batch_bytes: 0,
        max_file_bytes,
    };
    imp.dir_ids.insert("/".to_string(), 1);

    db.import_begin()?;
    let result = (|| -> Result<()> {
        let root_item = Item {
            abs: real_path.to_path_buf(),
            rel: String::new(),
            meta: root_meta.clone(),
        };
        if dest == "/" {
            if !root_meta.is_dir() {
                return Err(VfsError::InvalidPath(
                    "cannot import a file onto /".to_string(),
                ));
            }
        } else {
            imp.import_item(&root_item, &dest)?;
        }
        let mut seen = HashSet::new();
        for item in &items {
            let vpath = join(&dest, &item.rel);
            imp.import_item(item, &vpath)?;
            seen.insert(vpath);
            imp.maybe_commit()?;
        }
        if args.delete && root_meta.is_dir() {
            imp.delete_missing(&dest, &seen)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => db.import_commit()?,
        Err(e) => {
            db.import_rollback();
            return Err(e);
        }
    }
    Ok(imp.stats)
}

/// Import for non-SQLite backends: regular files and directories only.
fn import_legacy(
    backend: &Arc<VaultBackend>,
    args: &ImportArgs,
    real_path: &Path,
    metadata: &fs::Metadata,
) -> Result<ImportOutput> {
    let vfs = FileSystem::new(backend.clone());
    let mut stats = ImportOutput {
        vfs_path: args.vfs_path.clone(),
        ..Default::default()
    };
    if metadata.file_type().is_symlink() {
        return Err(VfsError::InvalidInput(format!(
            "refusing to import symlink '{}'",
            real_path.display()
        )));
    }
    let (total_size, file_count) = if metadata.is_file() {
        (metadata.len(), 1usize)
    } else {
        calculate_import_size(real_path, 0, args.max_depth)?
    };
    let quota_check = backend.check_quota(total_size, file_count as u64)?;
    if !quota_check.allowed {
        return Err(VfsError::QuotaExceeded(
            quota_check
                .reason
                .unwrap_or_else(|| "quota exceeded".to_string()),
        ));
    }
    if metadata.is_file() {
        let content = fs::read(real_path)?;
        stats.total_bytes += content.len() as u64;
        vfs.write_file(&args.vfs_path, &content)?;
        stats.files_imported += 1;
    } else {
        legacy_recursive(
            &vfs,
            real_path,
            &args.vfs_path,
            0,
            args.max_depth,
            &mut stats,
        )?;
    }
    Ok(stats)
}

fn legacy_recursive(
    vfs: &FileSystem,
    real_path: &Path,
    vfs_path: &str,
    depth: usize,
    max_depth: Option<usize>,
    stats: &mut ImportOutput,
) -> Result<()> {
    if max_depth.is_some_and(|max| depth > max) {
        return Ok(());
    }
    vfs.create_dir_all(vfs_path)?;
    stats.dirs_created += 1;
    for entry in fs::read_dir(real_path)? {
        let entry = entry?;
        let path = entry.path();
        let child = join(vfs_path, &entry.file_name().to_string_lossy());
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_file() {
            let content = fs::read(&path)?;
            stats.total_bytes += content.len() as u64;
            vfs.write_file(&child, &content)?;
            stats.files_imported += 1;
        } else if meta.is_dir() {
            legacy_recursive(vfs, &path, &child, depth + 1, max_depth, stats)?;
        }
    }
    Ok(())
}

/// Calculate total size and file count for import quota checking (legacy path; symlinks are
/// not followed and not counted).
fn calculate_import_size(
    real_path: &Path,
    depth: usize,
    max_depth: Option<usize>,
) -> Result<(u64, usize)> {
    if max_depth.is_some_and(|max| depth > max) {
        return Ok((0, 0));
    }
    let mut total_size = 0u64;
    let mut file_count = 0usize;
    for entry in fs::read_dir(real_path)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_file() {
            total_size += metadata.len();
            file_count += 1;
        } else if metadata.is_dir() {
            let (s, c) = calculate_import_size(&entry.path(), depth + 1, max_depth)?;
            total_size += s;
            file_count += c;
        }
    }
    Ok((total_size, file_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_when_calculating_import_size() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let file_path = root.join("file.txt");
        let link_path = root.join("link.txt");

        fs::write(&file_path, b"hello").unwrap();
        std::os::unix::fs::symlink(&file_path, &link_path).unwrap();

        let (bytes, count) = calculate_import_size(root, 0, None).unwrap();
        assert_eq!(bytes, 5);
        assert_eq!(count, 1);
    }

    fn args(excl: &[&str], incl: &[&str], gitignore: bool) -> ImportArgs {
        ImportArgs {
            real_path: String::new(),
            vfs_path: "/".into(),
            recursive: true,
            max_depth: None,
            exclude: excl.iter().map(|s| s.to_string()).collect(),
            gitignore,
            include: incl.iter().map(|s| s.to_string()).collect(),
            delete: false,
            checksum: false,
        }
    }

    #[test]
    fn filter_honours_gitignore_excludes_and_includes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/a")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join(".gitignore"), "node_modules\n/target\n*.log\n").unwrap();
        fs::write(root.join("src/main.rs"), "x").unwrap();
        fs::write(root.join("src/debug.log"), "x").unwrap();
        fs::write(root.join("node_modules/a/index.js"), "x").unwrap();
        fs::write(root.join("target/debug/out"), "x").unwrap();

        let rels = |a: &ImportArgs| -> Vec<String> {
            let (items, _) = Filter::new(root, a).unwrap().walk().unwrap();
            items.into_iter().map(|i| i.rel).collect()
        };

        let all = rels(&args(&[], &[], false));
        assert!(all.contains(&"target/debug/out".to_string()));

        let gi = rels(&args(&[], &[], true));
        assert!(gi.contains(&"src/main.rs".to_string()));
        assert!(!gi.iter().any(|p| p.starts_with("node_modules")));
        assert!(!gi.iter().any(|p| p.starts_with("target")));
        assert!(!gi.contains(&"src/debug.log".to_string()));

        let warm = rels(&args(&["*.log"], &["node_modules"], true));
        assert!(warm.contains(&"node_modules/a/index.js".to_string()));
        assert!(!warm.iter().any(|p| p.starts_with("target")));

        let ex = rels(&args(&["target", "src/*.log"], &[], false));
        assert!(!ex.iter().any(|p| p.starts_with("target")));
        assert!(ex.contains(&"node_modules/a/index.js".to_string()));
        assert!(!ex.contains(&"src/debug.log".to_string()));
    }
}

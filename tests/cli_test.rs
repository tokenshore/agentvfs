//! Integration tests for the avfs CLI.

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

/// Get a command for testing avfs
fn avfs() -> Command {
    Command::cargo_bin("avfs").unwrap()
}

#[test]
fn test_version() {
    avfs()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("avfs"));
}

#[test]
fn test_help() {
    avfs()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Virtual filesystem"));
}

#[test]
fn test_vault_create_and_list() {
    let home = tempdir().unwrap();
    let avfs_dir = home.path().join(".avfs");

    // Create vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Created vault"));

    // List vaults
    avfs()
        .env("HOME", home.path())
        .args(["vault", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("test-vault"));

    // Check vault file exists
    assert!(avfs_dir.join("vaults").join("test-vault.avfs").exists());
}

#[test]
fn test_vault_use() {
    let home = tempdir().unwrap();

    // Create vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "my-vault"])
        .assert()
        .success();

    // Use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "use", "my-vault"])
        .assert()
        .success()
        .stdout(predicate::str::contains("using vault"));
}

#[test]
fn test_write_and_cat() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/hello.txt", "Hello, World!"])
        .assert()
        .success();

    // Read the file
    avfs()
        .env("HOME", home.path())
        .args(["cat", "/hello.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Hello, World!"));
}

#[test]
fn test_mkdir_and_ls() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Create directory
    avfs()
        .env("HOME", home.path())
        .args(["mkdir", "/mydir"])
        .assert()
        .success();

    // List root
    avfs()
        .env("HOME", home.path())
        .args(["ls", "/"])
        .assert()
        .success()
        .stdout(predicate::str::contains("mydir"));
}

#[test]
fn test_cp_and_mv() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/original.txt", "Test content"])
        .assert()
        .success();

    // Copy file
    avfs()
        .env("HOME", home.path())
        .args(["cp", "/original.txt", "/copy.txt"])
        .assert()
        .success();

    // Verify copy exists
    avfs()
        .env("HOME", home.path())
        .args(["cat", "/copy.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Test content"));

    // Move file
    avfs()
        .env("HOME", home.path())
        .args(["mv", "/copy.txt", "/moved.txt"])
        .assert()
        .success();

    // Verify moved file exists
    avfs()
        .env("HOME", home.path())
        .args(["cat", "/moved.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Test content"));
}

#[test]
fn test_mv_directory_into_descendant_fails_without_corrupting_vault() {
    let home = tempdir().unwrap();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["mkdir", "/a"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["mkdir", "/a/b"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["mv", "/a", "/a/b"])
        .assert()
        .failure();

    avfs()
        .env("HOME", home.path())
        .args(["ls", "/"])
        .assert()
        .success()
        .stdout(predicate::str::contains("a"));

    avfs()
        .env("HOME", home.path())
        .args(["ls", "/a"])
        .assert()
        .success()
        .stdout(predicate::str::contains("b"));
}

#[test]
fn test_rm() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/to_delete.txt", "Delete me"])
        .assert()
        .success();

    // Delete file
    avfs()
        .env("HOME", home.path())
        .args(["rm", "/to_delete.txt"])
        .assert()
        .success();

    // Verify file is gone
    avfs()
        .env("HOME", home.path())
        .args(["cat", "/to_delete.txt"])
        .assert()
        .failure();
}

#[test]
fn test_tree() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Create some structure
    avfs()
        .env("HOME", home.path())
        .args(["mkdir", "/dir1"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["write", "/dir1/file.txt", "content"])
        .assert()
        .success();

    // Show tree
    avfs()
        .env("HOME", home.path())
        .args(["tree", "/"])
        .assert()
        .success()
        .stdout(predicate::str::contains("dir1"));
}

#[test]
fn test_versioning() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write initial version
    avfs()
        .env("HOME", home.path())
        .args(["write", "/versioned.txt", "Version 1"])
        .assert()
        .success();

    // Write second version
    avfs()
        .env("HOME", home.path())
        .args(["write", "/versioned.txt", "Version 2"])
        .assert()
        .success();

    // Check version log
    avfs()
        .env("HOME", home.path())
        .args(["log", "/versioned.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Version"));
}

#[test]
fn test_json_output() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/test.txt", "content"])
        .assert()
        .success();

    // List with JSON output
    avfs()
        .env("HOME", home.path())
        .args(["--json", "ls", "/"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"name\""));
}

#[test]
fn test_search() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write files with searchable content
    avfs()
        .env("HOME", home.path())
        .args([
            "write",
            "/searchable.txt",
            "This contains unique searchterm",
        ])
        .assert()
        .success();

    // Search for content
    avfs()
        .env("HOME", home.path())
        .args(["search", "searchterm"])
        .assert()
        .success()
        .stdout(predicate::str::contains("searchable.txt"));
}

fn avfs_in(home: &tempfile::TempDir, args: &[&str]) -> assert_cmd::assert::Assert {
    avfs()
        .env("HOME", home.path())
        .env("AVFS_HOME", home.path().join(".avfs"))
        .args(args)
        .assert()
}

fn search_vault() -> tempfile::TempDir {
    let home = tempdir().unwrap();
    avfs_in(&home, &["vault", "create", "test-vault"]).success();
    home
}

#[test]
fn test_grep_regex_and_no_match() {
    let home = search_vault();
    avfs_in(
        &home,
        &["write", "/log.txt", "error 42\nerror abc\nError 7"],
    )
    .success();

    avfs_in(&home, &["grep", "^error [0-9]+$"])
        .success()
        .stdout(predicate::str::contains("/log.txt:"))
        .stdout(predicate::str::contains("error 42"))
        .stdout(predicate::str::contains("1 match(es) found"));
    avfs_in(&home, &["grep", "missing"])
        .success()
        .stdout("No matches found for pattern: missing\n");
}

#[test]
fn test_grep_ignore_case_and_line_numbers_json() {
    let home = search_vault();
    avfs_in(&home, &["write", "/notes", "start\nRust\n\nRUST"]).success();

    let out = avfs_in(&home, &["--json", "grep", "-i", "-n", "rust"]).success();
    let json: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(json["pattern"], "rust");
    assert_eq!(json["count"], 2);
    assert_eq!(
        json["matches"],
        serde_json::json!([
            {"path": "/notes", "line_number": 2, "line": "Rust"},
            {"path": "/notes", "line_number": 4, "line": "RUST"}
        ])
    );
}

#[test]
fn test_grep_path_scope() {
    let home = search_vault();
    avfs_in(&home, &["mkdir", "/docs"]).success();
    avfs_in(&home, &["write", "/docs/inside", "needle"]).success();
    avfs_in(&home, &["write", "/outside", "needle"]).success();

    avfs_in(&home, &["grep", "needle", "/docs"])
        .success()
        .stdout(predicate::str::contains("/docs/inside:"))
        .stdout(predicate::str::contains("/outside").not());
}

#[test]
fn test_grep_limit_counts_lines() {
    let home = search_vault();
    avfs_in(&home, &["write", "/log", "hit one\nhit two"]).success();

    avfs_in(&home, &["grep", "hit", "--limit", "1"])
        .success()
        .stdout(predicate::str::contains("hit one"))
        .stdout(predicate::str::contains("hit two").not())
        .stdout(predicate::str::contains("1 match(es) found"));
}

#[test]
fn test_grep_invalid_regex() {
    let home = search_vault();
    avfs_in(&home, &["grep", "["])
        .failure()
        .stderr(predicate::str::contains("Invalid regex pattern"));
}

#[test]
fn test_find_name_glob() {
    let home = search_vault();
    avfs_in(&home, &["mkdir", "/docs"]).success();
    avfs_in(&home, &["write", "/docs/note.txt", "text"]).success();
    avfs_in(&home, &["write", "/docs/note.log", "log"]).success();

    avfs_in(&home, &["find", "--name", "*.txt"])
        .success()
        .stdout("/docs/note.txt\n");
}

#[test]
fn test_find_file_and_directory_types() {
    let home = search_vault();
    avfs_in(&home, &["mkdir", "/docs"]).success();
    avfs_in(&home, &["write", "/docs/note", "text"]).success();

    avfs_in(&home, &["find", "--type", "f"])
        .success()
        .stdout("/docs/note\n");
    avfs_in(&home, &["find", "--type", "d"])
        .success()
        .stdout("/docs\n");
}

#[test]
fn test_find_inclusive_size_bounds_json() {
    let home = search_vault();
    avfs_in(&home, &["write", "/small", "abc"]).success();
    avfs_in(&home, &["write", "/exact", "abcd"]).success();
    avfs_in(&home, &["write", "/large", "abcde"]).success();

    avfs_in(&home, &["find", "--min-size", "5"])
        .success()
        .stdout("/large\n");
    avfs_in(&home, &["find", "--max-size", "3"])
        .success()
        .stdout("/small\n");
    let out = avfs_in(
        &home,
        &["--json", "find", "--min-size", "4", "--max-size", "4"],
    )
    .success();
    let json: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(json["count"], 1);
    assert_eq!(
        json["results"],
        serde_json::json!([{"path": "/exact", "file_type": "file", "size": 4}])
    );
}

#[test]
fn test_find_depth_one() {
    let home = search_vault();
    avfs_in(&home, &["mkdir", "/docs"]).success();
    avfs_in(&home, &["mkdir", "/docs/sub"]).success();
    avfs_in(&home, &["write", "/docs/note", "text"]).success();
    avfs_in(&home, &["write", "/docs/sub/deep", "text"]).success();

    avfs_in(&home, &["find", "--type", "f"])
        .success()
        .stdout(predicate::str::contains("/docs/sub/deep"));
    // The starting directory is searched at depth zero.
    avfs_in(&home, &["find", "--depth", "1", "--type", "f"])
        .success()
        .stdout("/docs/note\n");
}

#[test]
fn test_find_tag_and_metadata() {
    let home = search_vault();
    avfs_in(&home, &["write", "/first", "one"]).success();
    avfs_in(&home, &["write", "/second", "two"]).success();
    avfs_in(&home, &["write", "/untagged", "three"]).success();
    avfs_in(&home, &["tag", "/first", "important"]).success();
    avfs_in(&home, &["tag", "/second", "draft"]).success();
    avfs_in(&home, &["meta", "/first", "author", "alice"]).success();
    avfs_in(&home, &["meta", "/second", "author", "bob"]).success();

    avfs_in(&home, &["find", "--tag", "important"])
        .success()
        .stdout("/first\n");
    avfs_in(&home, &["find", "--meta", "author=bob"])
        .success()
        .stdout("/second\n");
}

#[test]
fn test_find_limit() {
    let home = search_vault();
    avfs_in(&home, &["write", "/first", "one"]).success();
    avfs_in(&home, &["write", "/second", "two"]).success();

    avfs_in(&home, &["find", "--limit", "1"])
        .success()
        .stdout(predicate::in_iter(["/first\n", "/second\n"]));
}

#[test]
fn test_tags() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/tagged.txt", "content"])
        .assert()
        .success();

    // Add tag
    avfs()
        .env("HOME", home.path())
        .args(["tag", "/tagged.txt", "important"])
        .assert()
        .success();

    // List tags on file
    avfs()
        .env("HOME", home.path())
        .args(["tag", "--list", "/tagged.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("important"));
}

#[test]
fn test_metadata() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/metafile.txt", "content"])
        .assert()
        .success();

    // Set metadata
    avfs()
        .env("HOME", home.path())
        .args(["meta", "/metafile.txt", "author", "test"])
        .assert()
        .success();

    // Get metadata
    avfs()
        .env("HOME", home.path())
        .args(["meta", "/metafile.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("author"));
}

#[test]
fn test_snapshot() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write some files
    avfs()
        .env("HOME", home.path())
        .args(["write", "/snap.txt", "snapshot content"])
        .assert()
        .success();

    // Save snapshot
    avfs()
        .env("HOME", home.path())
        .args(["snapshot", "save", "test-snap"])
        .assert()
        .success();

    // List snapshots
    avfs()
        .env("HOME", home.path())
        .args(["snapshot", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("test-snap"));
}

#[test]
fn test_checkpoint_alias() {
    let home = tempdir().unwrap();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["write", "/checkpoint.txt", "checkpoint content"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["checkpoint", "save", "test-checkpoint"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["checkpoint", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("test-checkpoint"));
}

#[test]
fn test_snapshot_restore_preserves_tags_and_metadata() {
    let home = tempdir().unwrap();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["write", "/snap.txt", "snapshot content"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["tag", "/snap.txt", "important"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["meta", "/snap.txt", "owner", "alice"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["snapshot", "save", "full-state"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["rm", "/snap.txt"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["snapshot", "restore", "full-state"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["tag", "--list", "/snap.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("important"));

    avfs()
        .env("HOME", home.path())
        .args(["meta", "/snap.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("owner"));
}

#[test]
fn test_vault_fork_clones_contents() {
    let home = tempdir().unwrap();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "source-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["write", "/forked.txt", "fork me"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "fork", "source-vault", "fork-vault", "--use"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Forked vault"));

    avfs()
        .env("HOME", home.path())
        .args(["cat", "/forked.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("fork me"));

    avfs()
        .env("HOME", home.path())
        .args(["write", "/forked.txt", "fork changed"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["vault", "use", "source-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["cat", "/forked.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("fork me"))
        .stdout(predicate::str::contains("fork changed").not());
}

#[test]
fn test_stats() {
    let home = tempdir().unwrap();

    // Create and use vault
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    // Write a file
    avfs()
        .env("HOME", home.path())
        .args(["write", "/stats.txt", "some content"])
        .assert()
        .success();

    // Get stats
    avfs()
        .env("HOME", home.path())
        .args(["stats"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Files"));
}

#[test]
fn test_quota_allows_deduplicated_copy() {
    let home = tempdir().unwrap();
    let data = vec![b'a'; 1024 * 1024];

    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "test-vault"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["write", "/big.bin"])
        .write_stdin(data)
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["quota", "set", "max_size_mb", "1"])
        .assert()
        .success();

    avfs()
        .env("HOME", home.path())
        .args(["cp", "/big.bin", "/big-copy.bin"])
        .assert()
        .success();
}

#[test]
fn test_shared_blob_fork_shares_content() {
    let home = tempdir().unwrap();

    // Create a shared-blob vault and write content.
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "base", "--shared-blob"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "base", "write", "/hello.txt", "hello from base"])
        .assert()
        .success();

    // Content lives in the shared blob store beside the vaults dir.
    let blobs = home.path().join(".avfs").join("blobs.avfs");
    assert!(blobs.exists(), "shared blobs.avfs should exist");

    // A fork copies only the metadata DB; the shared blob store must not grow (no blob
    // duplication) — the core O(metadata) fork property, independent of content size.
    let blobs_before = std::fs::metadata(&blobs).unwrap().len();
    avfs()
        .env("HOME", home.path())
        .args(["vault", "fork", "base", "f1"])
        .assert()
        .success();
    let blobs_after = std::fs::metadata(&blobs).unwrap().len();
    assert_eq!(
        blobs_before, blobs_after,
        "fork must not duplicate blobs in the shared store"
    );

    // Read original content through the fork.
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "f1", "cat", "/hello.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hello from base"));

    // Mutating the fork does not affect the source (independence).
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "f1", "write", "/hello.txt", "changed in f1"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "base", "cat", "/hello.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hello from base"))
        .stdout(predicate::str::contains("changed in f1").not());

    // Deferred FTS: search still works in shared mode via on-demand (lazy) index rebuild.
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "base", "search", "hello"])
        .assert()
        .success()
        .stdout(predicate::str::contains("/hello.txt"));
}

#[test]
fn test_shared_blob_gc_reclaims_orphans() {
    let home = tempdir().unwrap();

    // Two shared-blob vaults with distinct content (two blobs in the shared store).
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "base", "--shared-blob"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "base", "write", "/a.txt", "unique-aaa-content"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "other", "--shared-blob"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "other", "write", "/b.txt", "unique-bbb-content"])
        .assert()
        .success();

    // Both blobs are referenced: store-wide GC finds nothing to reclaim.
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "base", "gc", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Found 0 orphaned"));

    // Delete one vault; its blob is now unreferenced and GC reclaims exactly it.
    avfs()
        .env("HOME", home.path())
        .args(["vault", "delete", "base", "-y"])
        .assert()
        .success();
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "other", "gc"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Deleted 1 orphaned"));

    // The surviving vault's content is intact.
    avfs()
        .env("HOME", home.path())
        .args(["--vault", "other", "cat", "/b.txt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("unique-bbb-content"));
}

#[test]
fn test_vault_create_no_use_keeps_current() {
    let home = tempdir().unwrap();
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "--no-use", "first"])
        .assert()
        .success();
    // Without --no-use the first vault would have become current.
    assert!(!home.path().join(".avfs/current").exists());
    avfs()
        .env("HOME", home.path())
        .args(["vault", "create", "main"])
        .assert()
        .success();
    let out = avfs()
        .env("HOME", home.path())
        .args(["--json", "vault", "create", "--no-use", "other"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["current"], false, "{json}");
    let current = std::fs::read_to_string(home.path().join(".avfs/current")).unwrap();
    assert_eq!(current.trim(), "main");
}

#[test]
fn test_avfs_home_overrides_home() {
    let home = tempdir().unwrap();
    let avfs_home = tempdir().unwrap();
    avfs()
        .env("HOME", home.path())
        .env("AVFS_HOME", avfs_home.path())
        .args(["vault", "create", "v"])
        .assert()
        .success();
    assert!(avfs_home.path().join("vaults/v.avfs").exists());
    assert!(!home.path().join(".avfs").exists());
    avfs()
        .env("HOME", home.path())
        .env("AVFS_HOME", avfs_home.path())
        .args(["vault", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("v"));
}

//! Checkpoint service for rollback-oriented workflows.

use chrono::Utc;

use crate::error::Result;
use crate::runtime::workspace::WorkspaceService;
use crate::storage::{SnapshotInfo, VaultBackend};

/// How many suffixed names to try when an automatic checkpoint name is already taken.
const MAX_AUTO_NAME_ATTEMPTS: u32 = 1000;

pub struct CheckpointService {
    workspaces: WorkspaceService,
}

impl CheckpointService {
    pub fn new() -> Result<Self> {
        Ok(Self {
            workspaces: WorkspaceService::new()?,
        })
    }

    pub fn with_workspaces(workspaces: WorkspaceService) -> Self {
        Self { workspaces }
    }

    pub fn create_auto(&self, vault: &str, description: Option<&str>) -> Result<SnapshotInfo> {
        let backend = self.workspaces.open(vault)?;
        self.create_on_backend(&backend, None, description)
    }

    /// Save a checkpoint. An explicit `name` is used as given (and fails if it exists);
    /// without one, a unique `checkpoint-<timestamp>` name is generated.
    pub fn create_on_backend(
        &self,
        backend: &VaultBackend,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<SnapshotInfo> {
        match name {
            Some(name) => backend.save_snapshot(name, description),
            None => save_auto_checkpoint(backend, description),
        }
    }
}

/// Save a checkpoint under an automatically generated, unique name.
///
/// The base name has millisecond precision (`checkpoint-YYYYMMDD-HHMMSS-mmm`). If it is
/// already taken, for example by another run in the same millisecond, `-2`, `-3`, ... is
/// appended until a free name is found.
fn save_auto_checkpoint(backend: &VaultBackend, description: Option<&str>) -> Result<SnapshotInfo> {
    let base = format!("checkpoint-{}", Utc::now().format("%Y%m%d-%H%M%S-%3f"));
    save_with_unique_name(backend, &base, description)
}

/// Save a checkpoint named `base`, or `base-2`, `base-3`, ... if that name is taken.
fn save_with_unique_name(
    backend: &VaultBackend,
    base: &str,
    description: Option<&str>,
) -> Result<SnapshotInfo> {
    let mut last_err = None;
    for attempt in 1..=MAX_AUTO_NAME_ATTEMPTS {
        let candidate = if attempt == 1 {
            base.to_owned()
        } else {
            format!("{base}-{attempt}")
        };
        if backend.get_snapshot(&candidate).is_ok() {
            continue;
        }
        match backend.save_snapshot(&candidate, description) {
            Ok(info) => return Ok(info),
            // Another process took the name between the check and the insert: try the next.
            Err(err) if backend.get_snapshot(&candidate).is_ok() => last_err = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        crate::error::VfsError::AlreadyExists(format!("{base}-{MAX_AUTO_NAME_ATTEMPTS}").into())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::BackendType;

    fn backend_types() -> Vec<BackendType> {
        #[allow(unused_mut)]
        let mut types = vec![BackendType::Sqlite];
        #[cfg(feature = "sled-backend")]
        types.push(BackendType::Sled);
        #[cfg(feature = "lmdb-backend")]
        types.push(BackendType::Lmdb);
        types
    }

    #[test]
    fn auto_checkpoints_in_quick_succession_get_unique_names() {
        for backend_type in backend_types() {
            let dir = tempfile::tempdir().unwrap();
            let backend = VaultBackend::open(&dir.path().join("v.avfs"), backend_type).unwrap();

            let names: Vec<String> = (0..5)
                .map(|_| save_auto_checkpoint(&backend, Some("auto")).unwrap().name)
                .collect();

            let mut unique = names.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), names.len(), "duplicate names: {names:?}");
            for name in &names {
                assert!(name.starts_with("checkpoint-"), "unexpected name {name}");
                backend.get_snapshot(name).unwrap();
            }
        }
    }

    #[test]
    fn taken_names_get_a_numeric_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let backend = VaultBackend::open(&dir.path().join("v.avfs"), BackendType::Sqlite).unwrap();
        let base = "checkpoint-20260404-120000-000";

        let first = save_with_unique_name(&backend, base, None).unwrap();
        let second = save_with_unique_name(&backend, base, None).unwrap();
        let third = save_with_unique_name(&backend, base, None).unwrap();
        assert_eq!(first.name, base);
        assert_eq!(second.name, format!("{base}-2"));
        assert_eq!(third.name, format!("{base}-3"));
    }

    #[test]
    fn explicit_names_are_used_as_given() {
        let dir = tempfile::tempdir().unwrap();
        let backend = VaultBackend::open(&dir.path().join("v.avfs"), BackendType::Sqlite).unwrap();

        // Names from the old second-precision format and user-chosen names keep working.
        for name in ["checkpoint-20260404-120000", "before-risky-change"] {
            let info = backend.save_snapshot(name, None).unwrap();
            assert_eq!(info.name, name);
            assert_eq!(backend.get_snapshot(name).unwrap().name, name);
            assert!(backend.save_snapshot(name, None).is_err());
        }
    }
}

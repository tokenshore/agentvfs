//! Checkpoint service for rollback-oriented workflows.

use chrono::Utc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::Result;
use crate::runtime::workspace::WorkspaceService;
use crate::storage::{SnapshotInfo, VaultBackend};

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

    pub fn create_on_backend(
        &self,
        backend: &VaultBackend,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<SnapshotInfo> {
        let checkpoint_name = name.map(ToOwned::to_owned).unwrap_or_else(|| {
            let seq = AUTO_CHECKPOINT_SEQ.fetch_add(1, Ordering::Relaxed);
            format!("checkpoint-{}-{seq}", Utc::now().format("%Y%m%d-%H%M%S%f"))
        });
        backend.save_snapshot(&checkpoint_name, description)
    }
}

static AUTO_CHECKPOINT_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{Config, VaultManager};

    #[test]
    fn auto_checkpoint_names_are_unique_within_a_second() {
        let dir = std::env::temp_dir().join(format!("avfs-checkpoint-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config::with_base_dir(dir.clone()).unwrap();
        VaultManager::with_config(config.clone())
            .create("test-vault")
            .unwrap();
        let service = CheckpointService::with_workspaces(WorkspaceService::with_config(config));

        let first = service.create_auto("test-vault", None).unwrap();
        let second = service.create_auto("test-vault", None).unwrap();

        assert_ne!(first.name, second.name);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

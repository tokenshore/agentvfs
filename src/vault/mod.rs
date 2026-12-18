//! Vault management module.

mod config;
mod manager;
pub mod mounts;

pub use config::Config;
pub use manager::{ForkInfo, VaultInfo, VaultManager};

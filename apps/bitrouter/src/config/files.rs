//! Bounded, installation-local managed file resources.
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FilesConfig {
    /// Enable the local Files API and managed inputs (SQLite/PostgreSQL only).
    pub enabled: bool,
    pub max_file_bytes: u64,
    pub owner_bytes: u64,
    pub instance_bytes: u64,
    pub owner_files: u64,
    pub instance_files: u64,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_file_bytes: 32 * 1024 * 1024,
            owner_bytes: 1024 * 1024 * 1024,
            instance_bytes: 4 * 1024 * 1024 * 1024,
            owner_files: 1000,
            instance_files: 10000,
        }
    }
}

impl FilesConfig {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.max_file_bytes > 0 && self.max_file_bytes <= 32 * 1024 * 1024,
            "files.max_file_bytes must be between 1 and 33554432"
        );
        anyhow::ensure!(
            self.owner_bytes >= self.max_file_bytes
                && self.instance_bytes >= self.owner_bytes
                && self.instance_bytes <= i64::MAX as u64
                && self.owner_files > 0
                && self.instance_files >= self.owner_files
                && self.instance_files <= 100_000,
            "invalid Files quota limits"
        );
        Ok(())
    }
}

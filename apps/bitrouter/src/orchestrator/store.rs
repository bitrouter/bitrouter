//! Private snapshots have one process owner and are published atomically.
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use super::state::Run;

pub(super) struct Store {
    pub(super) root: PathBuf,
    _owner: File,
    max_bytes: usize,
    pub key: crate::runtime_crypto::DeploymentKey,
}

impl Store {
    pub fn open(root: &Path, max_bytes: usize) -> Result<Self> {
        if !root.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(root)?;
        }
        ensure!(
            !root.symlink_metadata()?.file_type().is_symlink(),
            "state directory must not be a symbolic link"
        );
        let root = root.canonicalize()?;
        crate::paths::ensure_home_directory(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = root.metadata()?;
            ensure!(
                meta.uid() == rustix::process::geteuid().as_raw()
                    && meta.permissions().mode() & 0o077 == 0,
                "orchestrator state requires a private directory owned by this user"
            );
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits())?);
        }
        let owner = options.open(root.join("owner.lock"))?;
        ensure!(
            owner.metadata()?.is_file(),
            "invalid orchestrator owner file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                owner.metadata()?.nlink() == 1,
                "orchestrator lock must not have hard links"
            );
        }
        owner
            .try_lock()
            .context("orchestrator state already has an owner")?;
        let secret = crate::paths::get_or_create_continuation_key(&root)?;
        let key = crate::runtime_crypto::DeploymentKey::from_bytes(secret)?;
        Ok(Self {
            root,
            _owner: owner,
            max_bytes,
            key,
        })
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        let suffix = id
            .strip_prefix("resp_br_")
            .context("unknown response identity")?;
        ensure!(
            suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid response identity"
        );
        Ok(self.root.join(format!("{id}.json")))
    }

    pub fn save(&self, run: &Run) -> Result<()> {
        let bytes = serde_json::to_vec(run)?;
        ensure!(
            bytes.len() <= self.max_bytes,
            "orchestrator state exceeds byte limit"
        );
        let mut staging = tempfile::NamedTempFile::new_in(&self.root)?;
        staging.write_all(&bytes)?;
        staging.as_file().sync_all()?;
        staging.persist(self.path(run.id()?)?)?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    pub fn load(&self, owner: &str, id: &str) -> Result<Run> {
        let path = self.path(id)?;
        ensure!(
            !path.symlink_metadata()?.file_type().is_symlink(),
            "invalid state file"
        );
        let mut bytes = Vec::new();
        File::open(path)?
            .take(self.max_bytes as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= self.max_bytes, "state exceeds byte limit");
        let run: Run = serde_json::from_slice(&bytes)?;
        ensure!(
            matches!(
                run.format.as_str(),
                "bitrouter-orchestrator/1"
                    | "bitrouter-orchestrator/2"
                    | "bitrouter-orchestrator/3"
            ) && run.owner == owner
                && run.id()? == id,
            "response not found"
        );
        Ok(run)
    }

    pub fn delete(&self, owner: &str, id: &str) -> Result<()> {
        self.load(owner, id)?;
        std::fs::remove_file(self.path(id)?)?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }
}

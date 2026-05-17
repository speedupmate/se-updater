use crate::error::{IoContext, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

pub struct SetupLock {
    file: File,
    path: PathBuf,
}

impl SetupLock {
    pub fn acquire(root: &Path) -> Result<Self> {
        let path = lock_path(root);
        let dir = path.parent().expect("lock path has parent");
        fs::create_dir_all(dir).with_path(dir)?;

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .with_path(&path)?;
        file.lock_exclusive().with_path(&path)?;

        Ok(Self { file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SetupLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn lock_path(root: &Path) -> PathBuf {
    root.join("var/se-updater/locks/setup-upgrade.lock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_creates_expected_lock_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = SetupLock::acquire(dir.path()).expect("lock acquired");

        assert!(lock.path().is_file());
        assert_eq!(lock.path(), lock_path(dir.path()));
    }
}

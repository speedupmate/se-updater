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
        let file = open_lock_file(&path)?;
        file.lock_exclusive().with_path(&path)?;

        Ok(Self { file, path })
    }

    /// Non-blocking variant for diagnostics. Returns `Ok(None)` when another process holds the
    /// lock instead of waiting for it.
    pub fn try_acquire(root: &Path) -> Result<Option<Self>> {
        let path = lock_path(root);
        let file = open_lock_file(&path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(None),
            Err(error) => Err(error).with_path(&path),
        }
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

fn open_lock_file(path: &Path) -> Result<File> {
    let dir = path.parent().expect("lock path has parent");
    fs::create_dir_all(dir).with_path(dir)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_path(path)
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

    #[test]
    fn try_acquire_reports_contention_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let held = SetupLock::acquire(dir.path()).expect("lock acquired");

        let contended = SetupLock::try_acquire(dir.path()).expect("try_acquire ok");
        assert!(contended.is_none());

        drop(held);
        let free = SetupLock::try_acquire(dir.path()).expect("try_acquire ok");
        assert!(free.is_some());
    }
}

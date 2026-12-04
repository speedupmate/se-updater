use crate::error::{Error, IoContext, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a run waits silently before saying it is waiting for the lock.
const WAIT_NOTICE_AFTER: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub struct SetupLock {
    file: File,
    path: PathBuf,
}

impl SetupLock {
    #[cfg(test)]
    pub fn acquire(root: &Path) -> Result<Self> {
        let path = lock_path(root);
        let file = open_lock_file(&path)?;
        file.lock_exclusive().with_path(&path)?;

        Ok(Self { file, path })
    }

    /// Waits for the lock. After `WAIT_NOTICE_AFTER` it calls `on_wait` once with the lock path
    /// (callers print a notice); with a `timeout` it gives up with `Error::LockTimeout` instead
    /// of waiting forever.
    pub fn acquire_with(
        root: &Path,
        timeout: Option<Duration>,
        on_wait: impl FnOnce(&Path),
    ) -> Result<Self> {
        let path = lock_path(root);
        let file = open_lock_file(&path)?;
        let start = Instant::now();
        let mut on_wait = Some(on_wait);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self { file, path }),
                Err(error) if error.kind() == fs2::lock_contended_error().kind() => {}
                Err(error) => return Err(error).with_path(&path),
            }
            let waited = start.elapsed();
            if let Some(timeout) = timeout {
                if waited >= timeout {
                    return Err(Error::LockTimeout {
                        path,
                        seconds: timeout.as_secs(),
                    });
                }
            }
            if waited >= WAIT_NOTICE_AFTER {
                if let Some(notify) = on_wait.take() {
                    notify(&path);
                    if timeout.is_none() {
                        file.lock_exclusive().with_path(&path)?;
                        return Ok(Self { file, path });
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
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

    #[test]
    fn acquire_with_times_out_and_reports_waiting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _held = SetupLock::acquire(dir.path()).expect("lock acquired");

        let mut notified = None;
        let start = Instant::now();
        let result =
            SetupLock::acquire_with(dir.path(), Some(Duration::from_millis(1300)), |path| {
                notified = Some(path.to_path_buf())
            });

        assert!(matches!(result, Err(Error::LockTimeout { .. })));
        assert_eq!(notified, Some(lock_path(dir.path())));
        assert!(start.elapsed() >= Duration::from_millis(1300));
    }

    #[test]
    fn acquire_with_free_lock_does_not_notify() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = SetupLock::acquire_with(dir.path(), Some(Duration::ZERO), |_| {
            panic!("must not wait for a free lock")
        })
        .expect("free lock");
        assert_eq!(lock.path(), lock_path(dir.path()));
    }
}

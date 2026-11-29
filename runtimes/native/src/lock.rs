//! Single-instance guard for the data directory.
//!
//! The lock file is opened without truncation and locked exclusively with
//! `File::try_lock` (an advisory `flock` on Unix). Opening never truncates, so
//! a losing second process cannot corrupt the holder's state file, and the
//! kernel releases the lock automatically when the process exits, even after
//! `SIGKILL`.
//!
//! The lock is taken on `data_dir/mergespan.lock` *before* SQLite is opened.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Name of the advisory lock file inside the data directory.
pub const LOCK_FILE: &str = "mergespan.lock";

/// Why the process may not run.
#[derive(Debug)]
pub enum LockError {
    /// Another live process holds the data directory.
    Held,
    /// The directory or lock file could not be created.
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held => f.write_str("another MergeSpan instance holds the data directory"),
            Self::Io(e) => write!(f, "data directory lock failed: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Holds the advisory lock until dropped.
#[derive(Debug)]
pub struct DataDirLock {
    path: PathBuf,
    _file: File,
}

impl DataDirLock {
    /// Acquire the exclusive data-directory lock.
    ///
    /// The directory is created if missing. The lock file is opened with
    /// `create(true)` but **not** `truncate(true)`; truncation only happens
    /// after the lock is won, so a second process can never destroy the
    /// holder's recorded PID.
    pub fn acquire(directory: &Path) -> Result<Self, LockError> {
        std::fs::create_dir_all(directory).map_err(LockError::Io)?;
        let path = directory.join(LOCK_FILE);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(LockError::Io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(LockError::Held),
            Err(TryLockError::Error(e)) => return Err(LockError::Io(e)),
        }
        // Now that the lock is held, record the owner. Failure to write the
        // PID is not fatal: the lock itself is what excludes a second process.
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();
        Ok(Self { path, _file: file })
    }

    /// Lock file location, for diagnostics.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mergespan-native-lock-{tag}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn second_acquire_in_the_same_process_is_rejected() {
        let directory = temp_dir("same-process");
        let first = DataDirLock::acquire(&directory).unwrap();
        let second = DataDirLock::acquire(&directory);
        assert!(matches!(second, Err(LockError::Held)));
        drop(first);
        // After release a new instance may acquire it again.
        let third = DataDirLock::acquire(&directory).unwrap();
        drop(third);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn acquiring_does_not_truncate_before_locking() {
        // Write a sentinel as if another process owned the file, then prove a
        // losing acquire leaves the bytes intact.
        let directory = temp_dir("no-truncate");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(LOCK_FILE);
        std::fs::write(&path, b"4242\n").unwrap();

        // Simulate a holder by locking the file from this test.
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.try_lock().unwrap();

        let error = DataDirLock::acquire(&directory).unwrap_err();
        assert!(matches!(error, LockError::Held));
        assert_eq!(std::fs::read(&path).unwrap(), b"4242\n");
        drop(holder);
        let _ = std::fs::remove_dir_all(&directory);
    }
}

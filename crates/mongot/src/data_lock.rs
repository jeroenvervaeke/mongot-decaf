//! One server per data directory. The reference has no such lock in 1.80.0: a second server on
//! the same directory moves the first one's index files to the trash, and the first crashes. The
//! message is the one of its unused `FileLockGuard.withPersistent`.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// The lock file in the data directory.
const LOCK_FILE: &str = "mongot.lock";

/// Takes the exclusive lock of `data_path`. It holds until the returned file is dropped, or
/// until the process ends.
pub fn lock(data_path: &Path) -> std::io::Result<File> {
    let path = data_path.join(LOCK_FILE);
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(std::io::Error::other(format!("Failed to acquire exclusive lock on {}. Another process may be running.", path.display())))
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_lock_fails_until_the_first_is_dropped() {
        let directory = std::env::temp_dir().join(format!("mongot-lock-{}", bson::oid::ObjectId::new()));
        std::fs::create_dir_all(&directory).expect("temp dir");

        let first = lock(&directory).expect("first lock");
        let refused = lock(&directory).expect_err("second lock");
        assert_eq!(
            refused.to_string(),
            format!("Failed to acquire exclusive lock on {}. Another process may be running.", directory.join(LOCK_FILE).display())
        );
        drop(first);
        assert!(lock(&directory).is_ok());

        std::fs::remove_dir_all(&directory).expect("cleanup");
    }
}

//! Folders for tests that are removed when the test ends, also when it fails.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A path in a new folder of its own under the temporary directory. The path itself does not
/// exist yet, so a test can create a file or a folder there. The folder, with everything in it,
/// is removed on drop.
pub struct Scratch {
    folder: PathBuf,
    path: PathBuf,
}

impl Scratch {
    /// Creates the folder, named after `name`, the process and a counter, so that tests that run
    /// at the same time never share one.
    pub fn new(name: &str) -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("mongot-test-{name}-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create a scratch folder");
        let path = folder.join(name);
        Self { folder, path }
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.folder));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_and_what_is_in_it_are_removed_on_drop() {
        let scratch = Scratch::new("drop");
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(scratch.join("file"), b"x").unwrap();
        std::fs::write(scratch.with_extension("sibling"), b"x").unwrap();
        let folder = scratch.parent().unwrap().to_path_buf();
        drop(scratch);
        assert!(!folder.exists());
    }

    #[test]
    fn two_scratches_with_the_same_name_do_not_share_a_folder() {
        let (first, second) = (Scratch::new("same"), Scratch::new("same"));
        assert_ne!(first.parent(), second.parent());
        assert!(!first.exists());
    }
}

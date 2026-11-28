//! Test-owned directories that only ever delete themselves.
//!
//! `crash_upload::tests::startup_upload_times_out_and_keeps_the_report` failed on Windows
//! because another test cleaned up with `remove_dir_all(path.parent().unwrap().parent())`.
//! That `parent()` chain resolved to the system temp dir itself, so the cleanup deleted
//! `pending-crash.json` out of every other test's directory while the upload was in flight.
//! The timing window is the 2s startup timeout, so the test passed or failed depending on
//! how the parallel test threads happened to interleave.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A unique directory under the system temp dir, removed when it drops.
///
/// The only path it ever removes is the one it created, and it refuses to be the temp dir
/// itself, so a test can never reach outside its own sandbox.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "postbox-{tag}-{}-{nanos}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        assert_ne!(
            self.path,
            std::env::temp_dir(),
            "a test dir must never be the system temp dir"
        );
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_test_dir_leaves_every_neighbour_alone() {
        let sentinel = std::env::temp_dir().join(format!(
            "postbox-neighbour-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&sentinel, b"keep me").unwrap();

        let own = TestDir::new("guard");
        std::fs::write(own.join("pending-crash.json"), b"{}").unwrap();
        let own_path = own.path().to_owned();
        drop(own);

        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"keep me",
            "a test dir removed a file it did not own"
        );
        assert!(!own_path.exists(), "a test dir must remove itself");
        let _ = std::fs::remove_file(sentinel);
    }

    /// The Windows failure came from a test that deleted the shared temp root by walking up
    /// with `parent().parent()`. That pattern is never valid in a test, so fail the build's
    /// own test run if one comes back.
    #[test]
    fn no_test_deletes_a_directory_it_did_not_create() {
        let offenders: Vec<String> = [
            include_str!("sync.rs"),
            include_str!("crash_upload.rs"),
            include_str!("main.rs"),
            include_str!("audio_service.rs"),
            include_str!("update_source.rs"),
        ]
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| line.contains("remove_dir_all") || line.contains("remove_file"))
        .filter(|line| {
            line.contains("temp_dir()")
                || line.contains("parent().unwrap().parent()")
                || line.contains("parent().and_then")
        })
        .map(str::to_owned)
        .collect();
        assert!(
            offenders.is_empty(),
            "a test cleanup reaches outside the directory it made: {offenders:#?}\n\
             Use crate::test_support::TestDir, which only removes itself."
        );
    }
}

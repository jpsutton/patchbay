//! A test's scratch folder under the temp dir, removed on drop (panic included). Tests must not
//! make `pb-*` folders with `temp_dir().join(..)`: they pile up (449k on one machine). Shared by
//! `patchbay-mesh` and the integration tests through `#[path]`, so it uses only `std`.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct TestDir(PathBuf);

impl TestDir {
    /// `<temp>/pb-<name>-<pid>-<nanos>-<n>`, created.
    pub fn new(name: &str) -> TestDir {
        static N: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("pb-{name}-{}-{nanos}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        // Canonical, so a test that compares paths is not tripped by a symlinked temp dir (macOS /var).
        TestDir(dir.canonicalize().unwrap_or(dir))
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for TestDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        // Best effort: a leftover folder must not fail a test.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

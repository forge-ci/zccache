#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::fs;
use std::path::Path;

use zccache::fingerprint::ScannedFile;

/// Create a file with content, creating parent dirs as needed.
pub fn create_file(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
}

/// Extract relative paths as a sorted Vec for assertion.
#[allow(dead_code)]
pub fn rel_paths(files: &[ScannedFile]) -> Vec<&str> {
    files.iter().map(|f| f.relative.as_str()).collect()
}

/// Wait for filesystem mtime to change.
/// On Windows NTFS, mtime granularity may not advance on rapid writes.
#[allow(dead_code)]
pub fn wait_for_mtime_change() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

/// Run a single environment-sensitive case in a fresh libtest process (#2548).
/// Return true only to the parent so the child executes the original assertions.
pub fn run_isolated(test: &str, configure: impl FnOnce(&mut std::process::Command)) -> bool {
    use zccache_core::config::{CommandEnvExt as _, EnvKey};
    if EnvKey::ZccacheTestChildRole.var().as_deref() == Ok(test) {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test])
        .env_key(EnvKey::ZccacheTestChildRole, test);
    configure(&mut command);
    let output = zccache_test_support::test_child::TestChild::spawn(command)
        .unwrap()
        .finish(std::time::Duration::from_secs(30))
        .unwrap();
    assert!(
        output.code == Some(0) && output.stdout_text().contains("1 passed"),
        "{test}: {} {}",
        output.stdout_text(),
        output.stderr_text()
    );
    true
}
